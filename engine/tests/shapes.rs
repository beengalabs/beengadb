//! Statements that differ only in their values share a shape: read once, and
//! for a SELECT, UPDATE or DELETE planned once. Whatever comes through a
//! shape is what the statement gives when read and planned by itself.

use beenga_engine::sql::{parse, shaped};
use beenga_engine::*;
use std::sync::{Arc, RwLock};

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

/// Teams, their members, and posts with ids of their own name.
fn schema(d: &mut Db) {
    for s in [
        "CREATE TABLE team (name VARCHAR(20), city VARCHAR(20))",
        "CREATE TABLE member IN team (name VARCHAR(20), points INT NOT NULL DEFAULT 0, price DECIMAL(8,2), joined DATE, note TEXT, KEY m_points (points), KEY m_name (name))",
        "CREATE TABLE post (pid BIGINT AUTO_INCREMENT PRIMARY KEY, uid INT NOT NULL, status INT NOT NULL, body VARCHAR(40), KEY p_uid (uid))",
    ] {
        ok(d, s);
    }
    let cities = ["Pune", "Oslo", "Lima"];
    for t in 0..6 {
        ok(d, &format!("INSERT INTO team (name, city) VALUES ('team {t}', '{}')", cities[t % 3]));
    }
    let names = ["asha", "o'brien", "m_1", "M1_x", "50% off", "it\\s", "", "zed", "a?b", "x--y"];
    for m in 0..60usize {
        let name = names[m % names.len()].replace('\\', "\\\\").replace('\'', "''");
        let note = if m % 4 == 0 { "NULL".to_string() } else { format!("'note {}'", m % 5) };
        ok(
            d,
            &format!("INSERT INTO member (team_id, name, points, price, joined, note) VALUES ({}, '{name}{}', {}, {}.{:02}, '2026-01-{:02}', {note})", m % 6 + 1, m / 10, (m as i64 * 7) % 23 - 5, m % 9, (m * 13) % 100, m % 28 + 1),
        );
    }
    for p in 0..80usize {
        ok(d, &format!("INSERT INTO post (uid, status, body) VALUES ({}, {}, 'post {p}')", p % 17 + 1, p % 3));
    }
}

/// Two databases with the same rows: one keeps plans, one plans every
/// statement as it comes.
fn pair() -> (Db, Db) {
    let (mut kept, mut fresh) = (Db::in_memory(), Db::in_memory());
    fresh.set_keeping(false);
    schema(&mut kept);
    schema(&mut fresh);
    (kept, fresh)
}

/// Put values in a text's `{}` places, in order.
fn with(text: &str, values: &[&str]) -> String {
    let mut out = String::new();
    let mut parts = text.split("{}");
    out.push_str(parts.next().unwrap());
    for (p, v) in parts.zip(values) {
        out.push_str(v);
        out.push_str(p);
    }
    assert_eq!(text.matches("{}").count(), values.len(), "{text}");
    out
}

/// What a shape is expected to be.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Is {
    /// Read through a shape, and its plan kept.
    Kept,
    /// Read through a shape; each statement planned by itself.
    Read,
    /// No shape: read the ordinary way.
    Plain,
}

/// Every table's rows, to compare two databases after a change.
fn all_rows(d: &mut Db) -> Vec<Output> {
    ["SELECT * FROM team ORDER BY id", "SELECT * FROM member ORDER BY id", "SELECT * FROM post ORDER BY pid"].iter().map(|q| ok(d, q)).collect()
}

const READS: &[(&str, &[&[&str]], Is)] = &[
    ("SELECT id, name, points FROM member WHERE id = {}", &[&["1"], &["7"], &["60"], &["61"], &["0"], &["999999"]], Is::Kept),
    ("SELECT id, name FROM member WHERE team_id = {} ORDER BY id", &[&["1"], &["6"], &["7"], &["0"]], Is::Kept),
    ("SELECT SUM(points) FROM member WHERE team_id = {}", &[&["1"], &["2"], &["6"], &["9"]], Is::Kept),
    ("SELECT COUNT(*), SUM(points), MIN(points) FROM member WHERE points > {}", &[&["0"], &["10"], &["17"], &["1000"]], Is::Kept),
    ("SELECT id FROM member WHERE points > -{} ORDER BY id", &[&["1"], &["4"], &["5"], &["100"]], Is::Kept),
    ("SELECT id FROM member WHERE points BETWEEN {} AND {} ORDER BY id", &[&["0", "5"], &["5", "0"], &["3", "3"], &["10", "17"]], Is::Kept),
    ("SELECT id FROM member WHERE id IN ({}, {}, {}) ORDER BY id", &[&["1", "2", "3"], &["3", "3", "3"], &["60", "61", "1"], &["0", "100", "200"]], Is::Kept),
    ("SELECT id FROM member WHERE name LIKE {} ORDER BY id", &[&["'a%'"], &["'%a'"], &["'m_1%'"], &["''"], &["'%'"], &["'M1\\_%'"], &["'50\\% off%'"], &["'%?%'"], &["\"z%\""]], Is::Kept),
    ("SELECT id FROM member WHERE name = {} ORDER BY id", &[&["'asha0'"], &["'o''brien1'"], &["'o\\'brien1'"], &["\"o'brien1\""], &["'x--y0'"], &["'a?b0'"], &["'nobody'"], &["'5'"]], Is::Kept),
    ("SELECT id, points FROM member WHERE points = {} ORDER BY id LIMIT {}", &[&["2", "0"], &["2", "1"], &["9", "3"], &["16", "100"]], Is::Kept),
    ("SELECT id FROM member ORDER BY id LIMIT {} OFFSET {}", &[&["3", "0"], &["3", "58"], &["0", "0"], &["100", "100"]], Is::Kept),
    ("SELECT id FROM member ORDER BY id DESC LIMIT {}, {}", &[&["0", "3"], &["58", "3"], &["0", "0"]], Is::Kept),
    ("SELECT id FROM member WHERE price > {} ORDER BY id", &[&["1.50"], &["8.99"], &["0.00"], &["99.99"]], Is::Kept),
    ("SELECT id FROM member WHERE price > {} AND points < {} ORDER BY id", &[&["1.5", "3"], &["7.9", "17"]], Is::Kept),
    ("SELECT id FROM member WHERE price = {} ORDER BY id", &[&["1e0"], &["2.5e0"], &["1e3"]], Is::Kept),
    ("SELECT m.id, t.name FROM member m JOIN team t ON t.id = m.team_id WHERE t.city = {} AND m.points > {} ORDER BY m.id", &[&["'Pune'", "3"], &["'Oslo'", "10"], &["'Lima'", "0"], &["'Rome'", "0"]], Is::Kept),
    ("SELECT m.id, p.pid FROM member m LEFT JOIN post p ON p.uid = m.id AND p.status = {} WHERE m.team_id = {} ORDER BY m.id, p.pid", &[&["0", "1"], &["2", "3"], &["9", "6"]], Is::Kept),
    ("SELECT id FROM member WHERE team_id IN (SELECT id FROM team WHERE city = {}) ORDER BY id", &[&["'Pune'"], &["'Lima'"], &["'Rome'"]], Is::Kept),
    ("SELECT id FROM member WHERE EXISTS (SELECT pid FROM post WHERE uid = member.id AND status = {}) AND points > {} ORDER BY id", &[&["0", "3"], &["2", "0"], &["7", "0"]], Is::Kept),
    // What an EXISTS selects is never seen: a value there heads no column.
    ("SELECT id FROM member WHERE EXISTS (SELECT {} FROM post WHERE uid = member.id AND status = {}) ORDER BY id", &[&["1", "0"], &["1", "2"], &["5", "7"], &["0", "1"]], Is::Kept),
    ("SELECT id FROM member WHERE NOT EXISTS (SELECT 'x', {} FROM post WHERE uid = member.id AND status = {} LIMIT {}) ORDER BY id", &[&["1", "0", "1"], &["1", "2", "0"], &["2", "2", "9"]], Is::Kept),
    ("SELECT id FROM member WHERE EXISTS (SELECT {} FROM post WHERE uid = member.id GROUP BY {}) ORDER BY id", &[&["1", "1"], &["2", "1"]], Is::Read),
    ("SELECT id FROM member WHERE EXISTS (SELECT status + {} FROM post WHERE uid = member.id) ORDER BY id", &[&["1"], &["2"]], Is::Plain),
    ("SELECT id FROM member WHERE points IN (SELECT {} FROM post) ORDER BY id", &[&["2"], &["9"]], Is::Plain),
    ("SELECT id, (SELECT COUNT(*) FROM post WHERE uid = member.id AND status = {}) FROM member WHERE id < {} ORDER BY id", &[&["0", "5"], &["1", "20"]], Is::Plain),
    ("SELECT team_id, COUNT(*) FROM member WHERE points > {} GROUP BY team_id HAVING COUNT(*) > {} ORDER BY team_id", &[&["0", "0"], &["5", "3"], &["5", "7"], &["100", "0"]], Is::Kept),
    ("SELECT id FROM member WHERE joined >= {} ORDER BY id", &[&["'2026-01-10'"], &["'2026-01-28'"], &["'2027-01-01'"]], Is::Kept),
    ("SELECT pid, body FROM post WHERE uid = {} ORDER BY pid DESC LIMIT {}", &[&["1", "2"], &["17", "1"], &["3", "100"], &["99", "5"]], Is::Kept),
    ("SELECT pid FROM post ORDER BY pid DESC LIMIT {}", &[&["1"], &["5"], &["0"]], Is::Kept),
    ("SELECT id FROM member WHERE COALESCE(note, {}) = {} ORDER BY id", &[&["'none'", "'none'"], &["'x'", "'note 1'"]], Is::Kept),
    ("SELECT id FROM member WHERE points + {} > {} ORDER BY id", &[&["1", "10"], &["100", "0"], &["0", "17"]], Is::Kept),
    ("SELECT id FROM member WHERE ROUND(price, {}) = {} ORDER BY id", &[&["0", "2.0"], &["1", "1.3"], &["1", "1.4"]], Is::Read),
    ("SELECT id FROM member WHERE ROUND(price, -{}) = {} ORDER BY id", &[&["0", "2"], &["1", "0"], &["1", "10"]], Is::Read),
    ("SELECT id, name FROM member WHERE id = {} OR name = {} ORDER BY id", &[&["1", "'zed0'"], &["100", "'zed5'"]], Is::Kept),
    ("SELECT id FROM member WHERE note IS NULL AND points > {} ORDER BY id", &[&["0"], &["9"]], Is::Kept),
    ("SELECT id FROM member WHERE CASE WHEN points > {} THEN {} ELSE {} END = {} ORDER BY id", &[&["5", "1", "2", "1"], &["0", "3", "4", "4"]], Is::Kept),
    ("SELECT id FROM member WHERE points IN ({}, {}) AND name <> {} ORDER BY id", &[&["2", "9", "'zed0'"], &["16", "5", "''"]], Is::Kept),
    ("SELECT DISTINCT team_id FROM member WHERE points >= {} ORDER BY team_id", &[&["0"], &["15"]], Is::Kept),
    ("SELECT x.id FROM (SELECT id, points FROM member WHERE team_id = {}) x WHERE x.points > {} ORDER BY x.id", &[&["1", "0"], &["4", "10"]], Is::Kept),
    ("SELECT id FROM member WHERE points > {} UNION SELECT id FROM member WHERE points < {} ORDER BY id", &[&["15", "-3"], &["100", "-100"]], Is::Kept),
    ("SELECT id FROM member WHERE points = {}", &[&["2"], &["'2'"], &["2.0"], &["2e0"], &["9"], &["'9'"], &["9.0"]], Is::Kept),
    // The digits of ROUND settle the digits of IF's result: 1 beside 1.00.
    ("SELECT id FROM member WHERE CONCAT(IF(id = 1, 1, ROUND(price, {})) + 0) = {} ORDER BY id", &[&["0", "'1.00'"], &["2", "'1.00'"], &["1", "'1.0'"]], Is::Read),
    ("SELECT team_id FROM member GROUP BY team_id HAVING SUM(points * {}) > {} AND SUM(points * 2) > 0 ORDER BY team_id", &[&["1", "0"], &["2", "0"]], Is::Read),
    // A value where a column is named, headed or ordered: never a kept plan.
    ("SELECT name, id FROM member WHERE points > {} ORDER BY {}, id LIMIT 5", &[&["10", "1"], &["10", "2"], &["3", "2"], &["3", "1"]], Is::Read),
    ("SELECT team_id, COUNT(*) FROM member WHERE points > {} GROUP BY {} ORDER BY team_id", &[&["0", "1"], &["5", "1"]], Is::Read),
    ("SELECT id, {} FROM member WHERE id = {}", &[&["5", "1"], &["'x'", "2"], &["6", "2"]], Is::Plain),
    // With an alias the column is headed by the alias, so the shape is read once; the value still stands in the list.
    ("SELECT id, points + {} AS more FROM member WHERE id = {}", &[&["5", "1"], &["6", "2"]], Is::Read),
    ("SELECT id AS {} FROM member WHERE id = {}", &[&["'a'", "1"], &["'b'", "2"]], Is::Plain),
    ("SELECT id FROM member WHERE id = {} /* by id */", &[&["1"], &["2"]], Is::Plain),
    ("SELECT id FROM member WHERE id = {} -- by id", &[&["1"], &["2"]], Is::Plain),
    ("SELECT id FROM member WHERE joined = DATE {}", &[&["'2026-01-03'"], &["'2026-01-04'"]], Is::Plain),
    ("SELECT id FROM member WHERE id = {}; SELECT 1", &[&["1"], &["2"]], Is::Plain),
];

/// How many shapes are remembered by the reader for the text, with values of
/// the same kinds: the same shape each time.
fn shape_of(text: &str) -> Option<(u64, bool)> {
    shaped(text).map(|s| (s.fill.shape.id, s.fill.shape.plannable))
}

#[test]
fn a_statement_through_its_shape_reads_as_it_does_by_itself() {
    for (text, sets, is) in READS {
        let mut ids = Vec::new();
        for values in *sets {
            let sql = with(text, values);
            let read = parse(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            // Twice: the first makes the shape, the second finds it.
            for _ in 0..2 {
                match shaped(&sql) {
                    Some(s) => {
                        assert_ne!(*is, Is::Plain, "{sql} has a shape");
                        assert_eq!(read.len(), 1);
                        assert_eq!(s.stmt, read[0], "{sql}");
                        assert_eq!(s.fill.shape.plannable, *is == Is::Kept, "{sql}");
                        ids.push((s.fill.shape.id, s.fill.values.len()));
                    }
                    None => assert_eq!(*is, Is::Plain, "{sql} has no shape"),
                }
            }
        }
        // Values of the same kinds share one shape. The last row of READS
        // mixes kinds on purpose: 2, '2', 2.0 and 2e0 are four shapes.
        if !text.ends_with("points = {}") {
            ids.dedup();
            assert!(ids.len() <= 1, "{text}: {ids:?}");
        }
    }
    let kinds: Vec<u64> = ["2", "'2'", "2.0", "2e0", "9", "'9'", "9.0", "2.00"].iter().map(|v| shape_of(&format!("SELECT id FROM member WHERE points = {v}")).unwrap().0).collect();
    assert_eq!(kinds[0], kinds[4]);
    assert_eq!(kinds[1], kinds[5]);
    assert_eq!(kinds[2], kinds[6]);
    let mut distinct = kinds.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 5, "a whole number, a text, one digit after the point, two digits, and a number with an exponent: {kinds:?}");
}

#[test]
fn only_plain_reads_and_changes_of_rows_have_a_shape() {
    for sql in [
        "CREATE TABLE t (a INT DEFAULT 5)",
        "ALTER TABLE member ADD COLUMN x INT DEFAULT 3",
        "SHOW TABLES",
        "EXPLAIN SELECT id FROM member WHERE id = 1",
        "SET @a = 5",
        "SELECT id FROM member WHERE id = @a",
        "SELECT @a := 5",
        "SELECT id FROM member WHERE id = ?",
        "CALL p(1)",
        "BEGIN",
        "TRUNCATE member",
        "select id from member where id = 1x",
        "SELECT id FROM member WHERE name = 'never closed",
        "SELECT id FROM member WHERE",
    ] {
        assert!(shaped(sql).is_none(), "{sql}");
    }
    for (sql, plannable) in [
        ("select id from member where id = 1", true),
        ("  SELECT id FROM member WHERE id = 1;", true),
        ("SELECT `id` FROM `member` WHERE `id` = 1", true),
        ("SELECT id FROM member", true),
        ("INSERT INTO post (uid, status, body) VALUES (1, 2, 'x')", false),
        ("INSERT INTO post (uid, status, body) VALUES (1, 2, 'x'), (3, 4, 'y')", false),
        ("UPDATE member SET points = 5 WHERE id = 1", true),
        ("DELETE FROM member WHERE id = 1", true),
        ("UPDATE member m JOIN team t ON t.id = m.team_id SET m.points = 1, t.city = 'x' WHERE m.id = 2", false),
    ] {
        let s = shaped(sql).unwrap_or_else(|| panic!("{sql} has a shape"));
        assert_eq!(s.fill.shape.plannable, plannable, "{sql}");
        assert_eq!(vec![s.stmt], parse(sql).unwrap(), "{sql}");
    }
    // Sixty-four values at most: an INSERT of many rows is read by itself.
    let row = |n: usize| (0..n).map(|i| format!("({i}, 1)")).collect::<Vec<_>>().join(", ");
    assert!(shaped(&format!("INSERT INTO post (uid, status) VALUES {}", row(32))).is_some());
    assert!(shaped(&format!("INSERT INTO post (uid, status) VALUES {}", row(33))).is_none());
    assert!(shaped(&format!("INSERT INTO post (uid, status, body) VALUES {}, (1, 1, 'x')", row(31))).is_none(), "65 values, the last at the very end");
    assert!(shaped(&format!("INSERT INTO post (uid, status) VALUES {}", row(5000))).is_none());
}

#[test]
fn a_kept_plan_gives_what_a_plan_made_for_the_statement_gives() {
    let (mut kept, mut fresh) = pair();
    let mut found = Vec::new();
    for (text, sets, is) in READS {
        let before = kept.kept_plans();
        // Every set of values, then every one again once the plan is kept.
        for values in sets.iter().chain(sets.iter()) {
            let sql = with(text, values);
            let (a, b) = (kept.execute_all(&sql), fresh.execute_all(&sql));
            match (a, b) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{sql}"),
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{sql}"),
                (a, b) => panic!("{sql}: {a:?} with plans kept, {b:?} without"),
            }
        }
        let after = kept.kept_plans();
        let made = (after.0 - before.0, after.1 - before.1);
        // The last row of READS is four shapes, one for each kind of value.
        let shapes = if text.ends_with("points = {}") { 4 } else { 1 };
        let want = match is {
            Is::Kept => (shapes, 0),
            Is::Read | Is::Plain => (0, 0),
        };
        if made != want {
            found.push(format!("{text}: {made:?}, expected {want:?}"));
        }
    }
    assert!(found.is_empty(), "plans kept and not kept:\n{}", found.join("\n"));
    assert_eq!(fresh.kept_plans(), (0, 0));
}

const CHANGES: &[(&str, &[&[&str]])] = &[
    ("UPDATE member SET points = points + {} WHERE id = {}", &[&["1", "1"], &["5", "60"], &["3", "61"], &["0", "2"], &["100", "7"]]),
    ("UPDATE member SET points = points - {} WHERE id = {}", &[&["1", "1"], &["200", "60"]]),
    ("UPDATE member SET points = -{} WHERE id = {}", &[&["1", "3"], &["7", "4"]]),
    ("UPDATE member SET name = {}, price = {} WHERE team_id = {} AND points < {}", &[&["'low'", "1.25", "1", "3"], &["'o''x'", "0.01", "5", "100"], &["'none'", "9.99", "9", "100"]]),
    ("UPDATE member SET points = {} WHERE name LIKE {}", &[&["4", "'a%'"], &["8", "'%0'"], &["9", "'nobody%'"]]),
    ("UPDATE member SET team_id = {} WHERE id = {}", &[&["2", "1"], &["6", "13"], &["2", "1"]]),
    ("UPDATE member SET note = {} WHERE id IN ({}, {})", &[&["'both'", "5", "6"], &["''", "6", "70"]]),
    ("UPDATE member SET points = points + {} WHERE team_id IN (SELECT id FROM team WHERE city = {})", &[&["2", "'Oslo'"], &["3", "'Rome'"]]),
    ("UPDATE post SET status = {} WHERE uid = {} AND status = {}", &[&["5", "1", "0"], &["6", "2", "1"], &["7", "99", "0"]]),
    ("UPDATE member SET points = {} WHERE id = {}", &[&["'12'", "9"], &["'13'", "10"]]),
    ("UPDATE member SET points = {} WHERE id = {}", &[&["1.6", "9"], &["2.4", "10"]]),
    ("UPDATE member SET price = {} WHERE id = {}", &[&["1234567.5", "9"], &["2.5", "9"]]),
    ("UPDATE member SET points = {} WHERE id = {}", &[&["99999999999", "9"], &["5", "9"]]),
    ("INSERT INTO post (uid, status, body) VALUES ({}, {}, {})", &[&["1", "0", "'new'"], &["2", "1", "'it''s'"], &["3", "2", "''"]]),
    ("INSERT INTO member (team_id, name, points) VALUES ({}, {}, {})", &[&["1", "'new'", "5"], &["99", "'lost'", "5"], &["2", "'two'", "-1"]]),
    ("DELETE FROM post WHERE uid = {} AND status = {}", &[&["3", "0"], &["4", "1"], &["99", "0"]]),
    ("DELETE FROM post WHERE pid = {}", &[&["1"], &["80"], &["81"], &["1"]]),
    ("DELETE FROM member WHERE id = {}", &[&["2"], &["59"], &["2"]]),
    ("DELETE FROM member WHERE points > {} AND team_id = {}", &[&["10", "3"], &["-100", "4"]]),
    ("DELETE FROM team WHERE id = {}", &[&["5"], &["50"]]),
];

#[test]
fn a_change_through_a_kept_plan_changes_what_the_statement_changes() {
    let (mut kept, mut fresh) = pair();
    for round in 0..2 {
        for (text, sets) in CHANGES {
            for values in *sets {
                let sql = with(text, values);
                let (a, b) = (kept.execute_all(&sql), fresh.execute_all(&sql));
                match (a, b) {
                    (Ok(a), Ok(b)) => assert_eq!(a, b, "{sql}"),
                    (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{sql}"),
                    (a, b) => panic!("{sql}: {a:?} with plans kept, {b:?} without"),
                }
                assert_eq!(all_rows(&mut kept), all_rows(&mut fresh), "after {sql}, round {round}");
            }
        }
    }
    kept.check_kept().unwrap();
    // Every UPDATE and DELETE above that isn't an INSERT has its plan kept:
    // 18 texts, two of them with three kinds of value for one column.
    let (plans, none) = kept.kept_plans();
    assert_eq!(none, 0);
    assert!(plans >= 18, "{plans} plans kept");
}

/// One row out of a query, as text.
fn cell(d: &mut Db, q: &str) -> String {
    match ok(d, q) {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(";"),
        o => panic!("{q}: {o:?}"),
    }
}

#[test]
fn a_kept_plan_is_not_used_once_a_definition_changes() {
    // Each change starts from a plan that is kept and has been used.
    let changes: &[&[&str]] = &[
        &["CREATE INDEX m_note ON member (note)"],
        &["DROP INDEX m_points ON member"],
        &["ALTER TABLE member DROP COLUMN name"],
        &["ALTER TABLE member ADD COLUMN extra INT DEFAULT 7 FIRST"],
        &["ALTER TABLE member MODIFY COLUMN points VARCHAR(10)"],
        &["ALTER TABLE member RENAME COLUMN points TO score", "ALTER TABLE member RENAME COLUMN price TO points"],
        &["RENAME TABLE member TO old_member", "CREATE TABLE member (points INT, note TEXT, name VARCHAR(20), price INT, team_id INT)", "INSERT INTO member (points, note, name, price, team_id) VALUES (3, 'a', 'b', 4, 1), (4, 'c', 'd', 5, 1)"],
        &["DROP TABLE post", "CREATE TABLE post (body VARCHAR(40), status INT NOT NULL, uid INT NOT NULL)", "INSERT INTO post (body, status, uid) VALUES ('x', 1, 1), ('y', 2, 1)"],
        &["CREATE TOP LIST top_points ON team BY SUM(member.points)"],
        &["CREATE TOP LIST top_points ON team BY SUM(member.points)", "DROP TOP LIST top_points"],
    ];
    let reads = [
        "SELECT * FROM member WHERE points = {} ORDER BY id",
        "SELECT name, points, price FROM member WHERE id = {}",
        "SELECT SUM(points) FROM member WHERE team_id = {}",
        "SELECT * FROM post WHERE uid = {} ORDER BY 1",
        "SELECT body FROM post WHERE status = {}",
    ];
    let writes = ["UPDATE member SET points = points + {} WHERE id = 2", "UPDATE member SET note = name WHERE points = {}", "DELETE FROM post WHERE status = {}"];
    for change in changes {
        let (mut kept, mut fresh) = pair();
        let both = |kept: &mut Db, fresh: &mut Db, v: &str| {
            for text in reads.iter().chain(writes.iter()) {
                let sql = with(text, &[v]);
                let (a, b) = (kept.execute_all(&sql), fresh.execute_all(&sql));
                match (a, b) {
                    (Ok(a), Ok(b)) => assert_eq!(a, b, "{sql} after {change:?}"),
                    (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{sql} after {change:?}"),
                    (a, b) => panic!("{sql} after {change:?}: {a:?} with plans kept, {b:?} without"),
                }
            }
        };
        both(&mut kept, &mut fresh, "1");
        both(&mut kept, &mut fresh, "2");
        let before = kept.kept_plans();
        assert!(before.0 >= 6, "plans are kept before the change: {before:?}");
        for s in *change {
            let (a, b) = (kept.execute_all(s), fresh.execute_all(s));
            assert_eq!(a.is_ok(), b.is_ok(), "{s}: {a:?} {b:?}");
            a.unwrap_or_else(|e| panic!("{s}: {e}"));
        }
        both(&mut kept, &mut fresh, "3");
        both(&mut kept, &mut fresh, "4");
        both(&mut kept, &mut fresh, "1");
    }
}

#[test]
fn a_definition_changed_and_taken_back_leaves_no_plan_for_what_was_not() {
    let (mut kept, mut fresh) = pair();
    let q = |n: u64| format!("SELECT name, points FROM member WHERE id = {n}");
    assert_eq!(ok(&mut kept, &q(1)), ok(&mut fresh, &q(1)));
    assert_eq!(ok(&mut kept, &q(2)), ok(&mut fresh, &q(2)));
    // Inside a transaction the table loses a column: the shape is planned
    // again for the table as it is, and that plan is kept.
    for d in [&mut kept, &mut fresh] {
        d.execute_all("BEGIN; ALTER TABLE member DROP COLUMN name").unwrap_err();
    }
    // ALTER TABLE runs by itself in MySQL and here: not inside a transaction
    // that could be rolled back. A statement that fails half way is the way
    // a definition is taken back.
    for d in [&mut kept, &mut fresh] {
        let _ = d.execute_all("ROLLBACK");
        ok(d, "ALTER TABLE member ADD COLUMN flag INT DEFAULT 1 FIRST");
        assert_eq!(cell(d, &q(3)), cell(d, "SELECT name, points FROM member WHERE id = 3 LIMIT 1"));
        // Refused, and what it had done so far undone: flag has no rows NULL.
        d.execute("ALTER TABLE member DROP COLUMN flag, ADD COLUMN flag2 INT NOT NULL DEFAULT 'x'").unwrap_err();
    }
    for n in 1..=5 {
        assert_eq!(ok(&mut kept, &q(n)), ok(&mut fresh, &q(n)));
        assert_eq!(cell(&mut kept, &format!("SELECT flag FROM member WHERE id = {n}")), "1");
    }
}

#[test]
fn answers_from_kept_totals_follow_the_setting_not_the_plan() {
    let (mut kept, _) = pair();
    let q = |n: u64| format!("SELECT SUM(points) FROM member WHERE team_id = {n}");
    let from_totals = |d: &Db, n: u64| d.select_counting(&q(n)).unwrap().1;
    let first = cell(&mut kept, &q(1));
    assert_eq!(cell(&mut kept, &q(1)), first);
    assert_eq!(from_totals(&kept, 1), 1);
    kept.set_kept(false);
    assert_eq!(cell(&mut kept, &q(1)), first);
    assert_eq!(from_totals(&kept, 1), 0);
    kept.set_kept(true);
    assert_eq!(cell(&mut kept, &q(1)), first);
}

#[test]
fn a_kept_plan_follows_the_rows_as_they_change() {
    // One shape, used far more often than a plan is kept for, while rows
    // come and go: each answer is the one a plan made then gives.
    let (mut kept, mut fresh) = pair();
    let mut seed = 0x2545F4914F6CDD1Du64;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for i in 0..3000u64 {
        let sql = match i % 4 {
            0 => format!("UPDATE member SET points = points + {} WHERE id = {}", next(5), 1 + next(70)),
            1 => format!("SELECT id, points FROM member WHERE points > {} ORDER BY id LIMIT {}", next(30), next(8)),
            2 if i % 40 == 2 => format!("INSERT INTO member (team_id, name, points) VALUES ({}, 'm{i}', {})", 1 + next(6), next(30)),
            2 => format!("SELECT SUM(points) FROM member WHERE team_id = {}", 1 + next(7)),
            _ => format!("SELECT m.id FROM member m JOIN team t ON t.id = m.team_id WHERE t.city = 'Pune' AND m.points > {} ORDER BY m.id", next(30)),
        };
        assert_eq!(kept.execute(&sql).unwrap(), fresh.execute(&sql).unwrap(), "{sql} (statement {i})");
    }
    assert_eq!(all_rows(&mut kept), all_rows(&mut fresh));
    kept.check_kept().unwrap();
    let (plans, none) = kept.kept_plans();
    assert!(plans >= 4 && none == 0, "{plans} kept, {none} not");
}

#[test]
fn readers_on_many_threads_share_kept_plans() {
    let (mut kept, mut fresh) = pair();
    let texts: Vec<String> = (0..70).flat_map(|n| [format!("SELECT id, name, points FROM member WHERE id = {n}"), format!("SELECT SUM(points) FROM member WHERE team_id = {}", n % 8), format!("SELECT id FROM member WHERE points > {} ORDER BY id LIMIT {}", n % 20, n % 6)]).collect();
    let want: Vec<Output> = texts.iter().map(|t| ok(&mut fresh, t)).collect();
    ok(&mut kept, &texts[0]);
    let (db, texts, want) = (Arc::new(RwLock::new(kept)), Arc::new(texts), Arc::new(want));
    let threads: Vec<_> = (0..8u64)
        .map(|t| {
            let (db, texts, want) = (db.clone(), texts.clone(), want.clone());
            std::thread::spawn(move || {
                for round in 0..40 {
                    for (i, text) in texts.iter().enumerate().skip((t as usize + round) % 3) {
                        let s = shaped(text).unwrap();
                        let got = db.read().unwrap().read_kept(100 + t, &s.stmt, Some(&s.fill)).expect("no one holds anything").unwrap();
                        assert_eq!(got, want[i], "{text}");
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(db.read().unwrap().kept_plans(), (3, 0));
}

#[test]
fn a_read_through_a_kept_plan_waits_for_what_another_transaction_holds() {
    let (mut kept, _) = pair();
    // What a read is found to meet: with this off it waits for it.
    kept.set_past(false);
    let run = |d: &mut Db, conn: u64, sql: &str| -> Result<Output, Error> {
        match shaped(sql) {
            Some(s) => d.run_kept(conn, s.stmt, false, Some(&s.fill)),
            None => d.run_as(conn, parse(sql).unwrap().remove(0), false),
        }
    };
    let q = |n: u64| format!("SELECT id FROM member WHERE points = {n} ORDER BY id");
    // The plan is kept, and used once, before anyone holds anything.
    let before = run(&mut kept, 2, &q(500)).unwrap();
    assert_eq!(before.rows().len(), 0);
    run(&mut kept, 2, &q(501)).unwrap();
    run(&mut kept, 1, "BEGIN").unwrap();
    run(&mut kept, 1, "UPDATE member SET points = 500 WHERE id = 3").unwrap();
    // The other connection's read of the value being written waits; a read
    // of another value, through the same kept plan, doesn't.
    assert!(matches!(run(&mut kept, 2, &q(500)), Err(Error::Blocked(_))));
    assert_eq!(run(&mut kept, 2, &q(777)).unwrap().rows().len(), 0);
    let s = shaped(&q(500)).unwrap();
    assert!(kept.read_kept(2, &s.stmt, Some(&s.fill)).is_none(), "the shared read gives way to one that can wait");
    let s = shaped(&q(778)).unwrap();
    assert!(kept.read_kept(2, &s.stmt, Some(&s.fill)).unwrap().unwrap().rows().is_empty());
    run(&mut kept, 1, "COMMIT").unwrap();
    assert_eq!(run(&mut kept, 2, &q(500)).unwrap().rows(), &[vec![Value::Int(3)]]);
    // And what a kept UPDATE holds is its own row, not the shape's first.
    run(&mut kept, 1, "BEGIN").unwrap();
    run(&mut kept, 1, "UPDATE member SET points = points * 2 WHERE id = 10").unwrap();
    run(&mut kept, 1, "UPDATE member SET points = points * 2 WHERE id = 11").unwrap();
    assert!(matches!(run(&mut kept, 2, "UPDATE member SET points = points * 2 WHERE id = 11"), Err(Error::Blocked(_))));
    kept.stop_waiting(2);
    run(&mut kept, 2, "UPDATE member SET points = points * 2 WHERE id = 12").unwrap();
    run(&mut kept, 1, "ROLLBACK").unwrap();
    kept.check_kept().unwrap();
}

#[test]
fn a_statement_with_no_shape_runs_as_itself_after_one_with_a_shape() {
    // The same texts, read through their shapes and read the ordinary way,
    // in turn: one read the ordinary way never runs with the values of the
    // one before it.
    let (mut kept, mut fresh) = pair();
    let texts = |n: u64| {
        [
            format!("UPDATE member SET points = points + {} WHERE id = {}", n + 1, n + 1),
            format!("SELECT id, points FROM member WHERE id = {}", n + 1),
            format!("DELETE FROM post WHERE pid = {}", n + 1),
            format!("SELECT COUNT(*) FROM post WHERE pid < {}", n + 10),
        ]
    };
    for n in 0..40u64 {
        for (i, sql) in texts(n).iter().enumerate() {
            let through_shape = (n + i as u64) % 2 == 0;
            let got = if through_shape { kept.execute(sql).unwrap() } else { kept.run(parse(sql).unwrap().remove(0)).unwrap() };
            assert_eq!(got, fresh.execute(sql).unwrap(), "{sql}");
        }
    }
    assert_eq!(all_rows(&mut kept), all_rows(&mut fresh));
    // A procedure's statements run inside the CALL, each as itself.
    for d in [&mut kept, &mut fresh] {
        d.execute("CREATE PROCEDURE bump(IN who INT) BEGIN UPDATE member SET points = points + 1 WHERE id = who; SELECT id, points FROM member WHERE id = who; END").unwrap();
    }
    for n in 1..=6 {
        let (shape, call) = (format!("UPDATE member SET points = points + 1 WHERE id = {}", n + 20), format!("CALL bump({n})"));
        assert_eq!(kept.execute(&shape).unwrap(), fresh.execute(&shape).unwrap());
        assert_eq!(kept.execute(&call).unwrap(), fresh.execute(&call).unwrap());
    }
    assert_eq!(all_rows(&mut kept), all_rows(&mut fresh));
}

/// An UPDATE or DELETE by id runs the plan kept for its shape as it is, its
/// values read where they stand. It changes the rows it would with every
/// statement planned by itself, and gives the same errors.
#[test]
fn a_change_by_id_is_the_same_through_a_kept_plan() {
    let run = |keep: bool| -> Vec<String> {
        let mut d = Db::in_memory();
        d.set_keeping(keep);
        d.execute_all("CREATE TABLE a (n INT, m DECIMAL(8,2), w TEXT, u INT UNIQUE); CREATE TABLE b IN a (n INT NOT NULL DEFAULT 0);").unwrap();
        for i in 1..=12 {
            d.execute(&format!("INSERT INTO a (n, m, w, u) VALUES ({i}, {i}.25, 'w{i}', {i})")).unwrap();
            d.execute(&format!("INSERT INTO b (a_id, n) VALUES ({i}, {i})")).unwrap();
        }
        let ids = ["1", "2", "-2", "0", "12", "13", "99999999999999999999", "3.0", "3.5", "4e0", "'5'", "'x'", "9223372036854775807"];
        let mut out = Vec::new();
        for id in ids {
            for q in [
                format!("UPDATE a SET n = n + 7 WHERE id = {id}"),
                format!("UPDATE a SET n = 0 - n, m = m * 2 - 0.5 WHERE id = {id} AND n > 3"),
                format!("UPDATE a SET n = -4, w = 'q''{}' WHERE {id} = id AND (w IS NOT NULL OR n BETWEEN 1 AND 5)", id.replace('\'', "")),
                format!("UPDATE a SET n = -n WHERE id = {id} AND NOT n = 2"),
                format!("UPDATE a SET u = 7 WHERE id = {id}"),
                format!("UPDATE a SET n = n * 9000000000000000000 WHERE id = {id}"),
                format!("UPDATE b SET a_id = 6 WHERE id = {id}"),
                format!("UPDATE a SET w = CONCAT(w, 'k', {id}) WHERE id = {id}"),
                format!("UPDATE a SET n = (SELECT MAX(n) FROM b WHERE n < 50) WHERE id = {id}"),
                format!("DELETE FROM b WHERE id = {id} AND n <> 2"),
            ] {
                // Twice: the first may be what makes the kept plan.
                for _ in 0..2 {
                    out.push(format!("{q}: {:?}", d.execute(&q).map_err(|e| e.to_string())));
                }
            }
            for q in ["SELECT id, n, m, w, u FROM a ORDER BY id", "SELECT id, a_id, n FROM b ORDER BY id", "SELECT a_id, COUNT(*), SUM(n) FROM b GROUP BY a_id ORDER BY a_id"] {
                out.push(format!("{:?}", d.execute(q).unwrap().rows()));
            }
        }
        assert!(!keep || d.kept_plans().0 >= 6, "{:?}", d.kept_plans());
        out
    };
    let (kept, plain) = (run(true), run(false));
    for (k, p) in kept.iter().zip(&plain) {
        assert_eq!(k, p);
    }
    assert_eq!(kept.len(), plain.len());
}

/// Run as the server does: by the shape, for a connection.
fn by(d: &mut Db, conn: u64, sql: &str) -> Result<Output, Error> {
    match shaped(sql) {
        Some(s) => d.run_kept(conn, s.stmt, false, Some(&s.fill)),
        None => d.run_as(conn, parse(sql).unwrap().remove(0), false),
    }
}

/// An UPDATE by id whose shape has run before finds its row once and works
/// the new one out from what is kept. Tables with everything an UPDATE has to
/// mind: a worked-out column, a CHECK on a row and one on a total, unique and
/// other indexes, a column stamped with the time, foreign keys by id and by
/// value, rows that follow a value, a link, and a row five levels down (its
/// key is too long to lie in place). It ends in the same rows, counts and
/// refusals as with every statement planned by itself.
#[test]
fn a_change_by_id_minds_all_an_update_minds() {
    let run = |keep: bool| -> Vec<String> {
        let mut d = Db::in_memory();
        d.set_keeping(keep);
        for s in [
            "CREATE TABLE tag (name TEXT)",
            "CREATE TABLE a (code INT NOT NULL UNIQUE, n INT, twice INT GENERATED ALWAYS AS (n * 2) STORED, price DECIMAL(6,2) NOT NULL DEFAULT 1, kind ENUM('x','y'), CHECK (n < 50), KEY k (n))",
            "CREATE TABLE b IN a (n INT NOT NULL DEFAULT 0, note TEXT, CHECK (SUM(n) <= 60), KEY bn (n, note))",
            "CREATE TABLE c IN b (n INT)",
            "CREATE TABLE e IN c (n INT)",
            "CREATE TABLE f IN e (n INT, m DECIMAL(9,3))",
            // Named by its value, so a change to it is followed; "a" is named by no one.
            "CREATE TABLE coded (code INT NOT NULL UNIQUE, n INT)",
            "CREATE TABLE names (a_code INT, b_id BIGINT, n INT, FOREIGN KEY (a_code) REFERENCES coded (code) ON UPDATE CASCADE, FOREIGN KEY (b_id) REFERENCES b (id))",
            "CREATE TABLE tagged IN a ALSO tag (n INT)",
        ] {
            ok(&mut d, s);
        }
        ok(&mut d, "INSERT INTO tag (name) VALUES ('t1'), ('t2')");
        for i in 1..=6 {
            ok(&mut d, &format!("INSERT INTO a (code, n, kind) VALUES ({}, {i}, 'x')", i * 100));
            ok(&mut d, &format!("INSERT INTO b (a_id, n, note) VALUES ({i}, {i}, 'n{i}')"));
            ok(&mut d, &format!("INSERT INTO c (b_id, n) VALUES ({i}, {i})"));
            ok(&mut d, &format!("INSERT INTO e (c_id, n) VALUES ({i}, {i})"));
            ok(&mut d, &format!("INSERT INTO f (e_id, n, m) VALUES ({i}, {i}, {i}.5)"));
            ok(&mut d, &format!("INSERT INTO coded (code, n) VALUES ({}, {i})", i * 100));
            ok(&mut d, &format!("INSERT INTO names (a_code, b_id, n) VALUES ({}, {i}, {i})", i * 100));
            ok(&mut d, &format!("INSERT INTO tagged (a_id, tag_id, n) VALUES ({i}, {}, {i})", i % 2 + 1));
        }
        let mut out = Vec::new();
        // Each shape runs once by itself and then by what is kept, with values that change
        // nothing, are refused, clash, don't fit, or name what isn't there.
        for (text, sets) in [
            ("UPDATE a SET n = {} WHERE id = {}", vec![["7", "1"], ["7", "1"], ["8", "2"], ["49", "3"], ["50", "3"], ["49", "99"], ["-3", "3"]]),
            ("UPDATE a SET n = n + {} WHERE id = {}", vec![["1", "1"], ["0", "1"], ["60", "2"], ["3000000000", "2"], ["2", "4"]]),
            ("UPDATE a SET code = {} WHERE id = {}", vec![["101", "1"], ["200", "1"], ["102", "1"], ["102", "1"], ["900", "2"]]),
            ("UPDATE coded SET code = {} WHERE id = {}", vec![["101", "1"], ["200", "1"], ["102", "1"], ["102", "1"], ["900", "2"]]),
            ("UPDATE coded SET n = {} WHERE id = {}", vec![["5", "1"], ["6", "1"]]),
            ("UPDATE a SET price = {} WHERE id = {}", vec![["2.5", "1"], ["3.14159", "1"], ["99999.5", "2"], ["2.50", "5"]]),
            ("UPDATE a SET price = price * {}, n = code - {} WHERE id = 4", vec![["2", "390"], ["2", "391"], ["2", "300"]]),
            ("UPDATE a SET kind = '{}' WHERE id = {}", vec![["y", "1"], ["y", "2"], ["z", "2"], ["x", "1"]]),
            ("UPDATE a SET twice = {} WHERE id = {}", vec![["1", "1"], ["2", "1"]]),
            ("UPDATE b SET n = {} WHERE id = {}", vec![["60", "1"], ["61", "1"], ["5", "1"], ["5", "2"], ["5", "2"]]),
            ("UPDATE b SET note = '{}' WHERE id = {}", vec![["p", "1"], ["q", "1"], ["q", "1"], ["", "3"]]),
            ("UPDATE f SET n = n * {}, m = m - n WHERE id = {}", vec![["3", "1"], ["3", "2"], ["1", "2"], ["5", "6"]]),
            ("UPDATE names SET b_id = {} WHERE id = {}", vec![["2", "1"], ["3", "1"], ["77", "1"], ["4", "2"]]),
            ("UPDATE names SET a_code = {} WHERE id = {}", vec![["300", "1"], ["400", "1"], ["123", "1"], ["300", "2"]]),
            ("UPDATE tagged SET tag_id = {} WHERE id = {}", vec![["2", "1"], ["1", "1"], ["9", "1"]]),
            ("UPDATE tagged SET a_id = {} WHERE id = {}", vec![["2", "1"], ["3", "1"], ["9", "1"]]),
            ("UPDATE tagged SET n = {} WHERE id = {} AND n > 2", vec![["3", "3"], ["4", "3"], ["2", "3"], ["9", "3"], ["9", "1"]]),
        ] {
            for v in sets {
                let q = v.iter().fold(text.to_string(), |t, x| t.replacen("{}", x, 1));
                out.push(format!("{q}: {:?}", d.execute(&q).map_err(|e| e.to_string())));
            }
            for t in ["a", "b", "c", "e", "f", "coded", "names", "tagged"] {
                out.push(format!("{t}: {:?}", ok(&mut d, &format!("SELECT * FROM {t} ORDER BY id"))));
            }
            for q in ["SELECT a_id, COUNT(*), SUM(n), MAX(n) FROM b GROUP BY a_id ORDER BY a_id", "SELECT SUM(n), SUM(m) FROM f WHERE a_id = 1", "SELECT id FROM a WHERE n = 7", "SELECT id FROM b WHERE n = 5 AND note = 'q'"] {
                out.push(format!("{q}: {:?}", ok(&mut d, q)));
            }
            d.check_kept().unwrap();
            d.check_indexes().unwrap();
        }
        out
    };
    let (kept, plain) = (run(true), run(false));
    for (k, p) in kept.iter().zip(&plain) {
        assert_eq!(k, p);
    }
    // Every kind of outcome was met.
    for want in ["affected: 1, last_id: None, matched: 1", "affected: 0, last_id: None, matched: 1", "affected: 0, last_id: None, matched: 0", "check ", "Duplicate entry", "foreign key", "can't be set", "isn't"] {
        assert!(kept.iter().any(|l| l.starts_with("UPDATE") && l.contains(want)), "{want}: {:#?}", kept.iter().filter(|l| l.starts_with("UPDATE")).collect::<Vec<_>>());
    }
}

/// The time a row changed is stamped by the short way too, only when the row
/// changes and only if the UPDATE doesn't set it.
#[test]
fn a_change_by_id_stamps_the_time() {
    let mut d = Db::in_memory();
    ok(&mut d, "CREATE TABLE t (n INT, at DATETIME(6) NULL ON UPDATE CURRENT_TIMESTAMP(6))");
    ok(&mut d, "INSERT INTO t (n, at) VALUES (1, NULL), (1, NULL), (1, NULL)");
    let at = |d: &mut Db, id: u64| ok(d, &format!("SELECT at FROM t WHERE id = {id}")).rows()[0][0].clone();
    for (id, n) in [(1, 2), (2, 1), (3, 5)] {
        by(&mut d, 1, &format!("UPDATE t SET n = {n} WHERE id = {id}")).unwrap();
    }
    assert!(!at(&mut d, 1).is_null() && at(&mut d, 2).is_null() && !at(&mut d, 3).is_null());
    for id in [1, 2] {
        by(&mut d, 1, &format!("UPDATE t SET n = 9, at = '2020-01-0{id} 00:00:00' WHERE id = {id}")).unwrap();
        assert!(format!("{}", at(&mut d, id)).starts_with(&format!("2020-01-0{id}")));
    }
}

/// What is kept for an UPDATE by id goes with the definitions it was made
/// for: a column added in front of the one it sets, a CHECK, another table of
/// the same name.
#[test]
fn a_change_by_id_forgets_what_a_new_definition_changes() {
    let mut d = Db::in_memory();
    ok(&mut d, "CREATE TABLE t (a INT, b INT)");
    ok(&mut d, "INSERT INTO t (a, b) VALUES (1, 1), (2, 2)");
    let set = |d: &mut Db, b: i64| by(d, 1, &format!("UPDATE t SET b = {b} WHERE id = 1"));
    for b in [5, 6, 7] {
        set(&mut d, b).unwrap();
    }
    ok(&mut d, "ALTER TABLE t ADD COLUMN z INT NOT NULL DEFAULT 3 FIRST");
    set(&mut d, 8).unwrap();
    set(&mut d, 9).unwrap();
    assert_eq!(ok(&mut d, "SELECT z, a, b FROM t WHERE id = 1").rows(), &[vec![Value::Int(3), Value::Int(1), Value::Int(9)]]);
    ok(&mut d, "ALTER TABLE t MODIFY COLUMN b INT CHECK (b < 20)");
    set(&mut d, 10).unwrap();
    assert!(set(&mut d, 30).is_err());
    ok(&mut d, "DROP TABLE t");
    assert!(set(&mut d, 1).unwrap_err().to_string().contains("no table"));
    ok(&mut d, "CREATE TABLE t (b TEXT, a INT)");
    ok(&mut d, "INSERT INTO t (b, a) VALUES ('x', 4)");
    set(&mut d, 1).unwrap();
    set(&mut d, 2).unwrap();
    assert_eq!(ok(&mut d, "SELECT b, a FROM t").rows(), &[vec![Value::Text("2".into()), Value::Int(4)]]);
}

/// The short way for a change takes what a transaction has to: its row, the
/// row its key names, a unique value. And it is taken back whole.
#[test]
fn a_change_by_id_holds_and_gives_back_its_row() {
    let mut d = Db::in_memory();
    for s in ["CREATE TABLE p (n INT UNIQUE, w INT)", "CREATE TABLE r (p_id BIGINT, n INT, FOREIGN KEY (p_id) REFERENCES p (id))", "INSERT INTO p (n, w) VALUES (1, 1), (2, 2), (3, 3), (4, 4)", "INSERT INTO r (p_id, n) VALUES (1, 1), (1, 2)"] {
        ok(&mut d, s);
    }
    let (n, w, key) = (|n: i64, id: i64| format!("UPDATE p SET n = {n} WHERE id = {id}"), |w: i64, id: i64| format!("UPDATE p SET w = {w} WHERE id = {id}"), |p: i64, id: i64| format!("UPDATE r SET p_id = {p} WHERE id = {id}"));
    // Every shape has run, so each below goes the short way.
    for q in [n(1, 1), w(1, 1), key(2, 1), key(1, 1)] {
        by(&mut d, 1, &q).unwrap();
    }
    let blocked = |d: &mut Db, q: &str| {
        let b = matches!(by(d, 2, q), Err(Error::Blocked(_)));
        d.stop_waiting(2);
        b
    };
    by(&mut d, 1, "BEGIN").unwrap();
    by(&mut d, 1, &n(9, 1)).unwrap();
    assert!(blocked(&mut d, &w(5, 1)), "the row itself");
    assert!(blocked(&mut d, &n(9, 2)), "the unique value taken");
    assert!(blocked(&mut d, &n(1, 2)), "the unique value given up");
    assert!(!blocked(&mut d, &n(20, 2)) && !blocked(&mut d, &w(7, 3)), "another row and another value");
    by(&mut d, 1, "ROLLBACK").unwrap();
    by(&mut d, 1, "BEGIN").unwrap();
    by(&mut d, 1, "DELETE FROM p WHERE id = 4").unwrap();
    assert!(blocked(&mut d, &key(4, 1)), "the row a key names");
    assert!(blocked(&mut d, &w(5, 4)), "a row deleted and not committed");
    by(&mut d, 1, "ROLLBACK").unwrap();
    // Refused half way through a transaction: only that statement is undone.
    by(&mut d, 1, "BEGIN").unwrap();
    by(&mut d, 1, &w(50, 1)).unwrap();
    assert!(by(&mut d, 1, &n(20, 1)).is_err(), "someone has 20");
    by(&mut d, 1, &w(51, 1)).unwrap();
    assert_eq!(by(&mut d, 1, "SELECT n, w FROM p WHERE id = 1").unwrap().rows(), &[vec![Value::Int(1), Value::Int(51)]]);
    by(&mut d, 1, "ROLLBACK").unwrap();
    assert_eq!(ok(&mut d, "SELECT n, w FROM p ORDER BY id").rows(), &[[1, 1], [20, 2], [3, 7], [4, 4]].map(|r| r.map(Value::Int).to_vec()));
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
}

/// A statement that went the short way is given back, to be dropped once the
/// database is let go.
#[test]
fn a_statement_run_the_short_way_is_given_back() {
    let mut d = Db::in_memory();
    ok(&mut d, "CREATE TABLE t (n INT)");
    ok(&mut d, "INSERT INTO t (n) VALUES (1)");
    let q = "UPDATE t SET n = n + 1 WHERE id = 1";
    by(&mut d, 1, q).unwrap();
    assert!(d.litter().is_none(), "the first run is the ordinary one");
    by(&mut d, 1, q).unwrap();
    // With every kept plan checked, both ways run and nothing is left.
    let checked = std::env::var("BEENGA_KEPT_CHECK").is_ok_and(|v| v == "1");
    assert_eq!(d.litter().is_none(), checked);
    assert!(d.litter().is_none());
}

/// Queries of one table by its id or its owner's run from the kept plan as it
/// is: the same rows and the same headers, whatever is asked of them, for
/// values that find rows, find none, or aren't whole numbers.
#[test]
fn a_read_by_id_or_owner_is_the_same_through_a_kept_plan() {
    let (mut kept, mut plain) = pair();
    ok(&mut kept, "CREATE INDEX tp ON member (team_id, points)");
    ok(&mut plain, "CREATE INDEX tp ON member (team_id, points)");
    let texts = [
        "SELECT * FROM member WHERE id = {}",
        "SELECT Name AS Who, points + {} FROM member WHERE id = 4",
        "SELECT Name AS Who, points FROM member WHERE id = {} AND points > -3",
        "SELECT name, -points, price * 2 FROM member m WHERE m.team_id = {} AND (note IS NULL OR points BETWEEN 1 AND 9) ORDER BY points DESC, id",
        "SELECT DISTINCT note FROM member WHERE team_id = {} ORDER BY note",
        "SELECT id FROM member WHERE team_id = {} ORDER BY id LIMIT 3",
        "SELECT id FROM member WHERE team_id = {} LIMIT 2 OFFSET 1",
        "SELECT SUM(points), COUNT(*), AVG(price), MIN(points), MAX(points), COUNT(note) FROM member WHERE team_id = {}",
        "SELECT SUM(points) AS Total FROM member WHERE team_id = {} AND points > 2",
        "SELECT team_id, SUM(points) FROM member WHERE team_id = {} GROUP BY team_id HAVING SUM(points) > 3",
        "SELECT points, COUNT(*) FROM member WHERE team_id = {} GROUP BY points ORDER BY points",
        "SELECT COUNT(DISTINCT note), GROUP_CONCAT(name ORDER BY id) FROM member WHERE team_id = {}",
        "SELECT body FROM post WHERE pid = {}",
        "SELECT name FROM member WHERE id = {} AND name LIKE 'a%'",
    ];
    for t in texts {
        for v in ["1", "2", "3", "0", "6", "7", "999", "-1", "1.0", "1.5", "'2'", "'x'", "9223372036854775807", "99999999999999999999"] {
            let q = t.replace("{}", v);
            for conn in [1, 2] {
                let (a, b) = (by(&mut kept, conn, &q), by(&mut plain, conn, &q));
                assert_eq!(format!("{a:?}"), format!("{b:?}"), "{q}");
            }
        }
        // The rows change under the kept plan.
        for d in [&mut kept, &mut plain] {
            ok(d, "UPDATE member SET points = points + 1, note = 'later' WHERE id = 1");
        }
    }
    // Kept totals turned off and on again, before and after the plan is first used.
    let q = |t: u64| format!("SELECT COUNT(*), SUM(points) FROM member WHERE team_id = {t} ");
    for on in [false, true, false, true] {
        kept.set_kept(on);
        for t in 1..=3 {
            assert_eq!(by(&mut kept, 1, &q(t)).unwrap(), by(&mut plain, 1, &q(t)).unwrap());
        }
    }
}

/// A read from a kept plan as it is sees only what is committed, or waits.
#[test]
fn a_read_by_id_or_owner_minds_open_transactions() {
    let (mut d, _) = pair();
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    let (row, sum, list) = (|i: u64| format!("SELECT points FROM member WHERE id = {i}"), |t: u64| format!("SELECT SUM(points) FROM member WHERE team_id = {t}"), |t: u64| format!("SELECT id, points FROM member WHERE team_id = {t} ORDER BY id"));
    for q in [row(1), row(2), sum(1), sum(2), list(1), list(2)] {
        by(&mut d, 2, &q).unwrap();
    }
    let before = by(&mut d, 2, &sum(1)).unwrap();
    by(&mut d, 1, "BEGIN").unwrap();
    // Member 1 is in team 1.
    by(&mut d, 1, "UPDATE member SET points = points + 1000 WHERE id = 1").unwrap();
    let shared = |d: &Db, q: &str| {
        let s = shaped(q).unwrap();
        d.read_kept(2, &s.stmt, Some(&s.fill)).map(|r| r.unwrap())
    };
    assert!(shared(&d, &row(1)).is_none() && shared(&d, &list(1)).is_none(), "the row being changed, and its team's rows");
    assert!(shared(&d, &row(2)).is_some() && shared(&d, &list(2)).is_some() && shared(&d, &sum(2)).is_some());
    assert_eq!(shared(&d, &sum(1)).unwrap(), before, "a total without the change");
    let mine = by(&mut d, 1, &sum(1)).unwrap();
    assert_ne!(mine, before, "its own change is there for the one who made it");
    by(&mut d, 1, "COMMIT").unwrap();
    assert_eq!(shared(&d, &sum(1)).unwrap(), mine);
}
