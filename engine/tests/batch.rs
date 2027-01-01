//! An INSERT of many plain rows has a shorter way (`src/batch.rs`). It must
//! come to what the ordinary way comes to, and leave nothing when it can't.

use beenga_engine::db::Error;
use beenga_engine::log::{Medium, Mem};
use beenga_engine::sql::parse;
use beenga_engine::types::Value;
use beenga_engine::{Db, Output};
use std::io;
use std::sync::{Arc, Mutex};

/// A log others can look at and break.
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

fn open(log: &Shared) -> Db {
    Db::open_on(Box::new(log.clone())).unwrap().0
}

fn on(bytes: &[u8]) -> Db {
    open(&Shared(Arc::new(Mutex::new(Mem { bytes: bytes.to_vec(), ..Mem::default() }))))
}

fn run(d: &mut Db, conn: u64, q: &str) -> Result<Output, Error> {
    let stmt = parse(q).unwrap_or_else(|e| panic!("{q}: {e}")).remove(0);
    d.run_as(conn, stmt, false)
}

fn said(r: Result<Output, Error>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("error: {e}"),
    }
}

const TABLES: &str = "
CREATE TABLE plain (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, k INT NOT NULL DEFAULT 7, c CHAR(12) NOT NULL DEFAULT '', d DECIMAL(8,2), KEY by_k (k), KEY by_kc (c, k));
CREATE TABLE bare (n INT, s TEXT);
CREATE TABLE own (id VARCHAR(10) PRIMARY KEY, n INT);
CREATE TABLE uniq (n INT UNIQUE, s VARCHAR(5));
CREATE TABLE parent (n INT);
CREATE TABLE child IN parent (n INT);
CREATE TABLE made (n INT, twice INT AS (n * 2) STORED);
CREATE TABLE checked (n INT CHECK (n < 90));
INSERT INTO parent (n) VALUES (1), (2), (3);
";

/// xorshift, so that a failure can be run again.
struct Rng(u64);
impl Rng {
    fn n(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn number(r: &mut Rng) -> String {
    match r.n(24) {
        0 => "NULL".into(),
        1 => "DEFAULT".into(),
        2 => "'12'".into(),
        3 => "(3 + 4)".into(),
        4 | 6 => format!("-{}", r.n(100)),
        5 => ["'x'", "99999999999", "1.5", "TRUE"][r.n(4) as usize].into(),
        _ => r.n(100).to_string(),
    }
}

fn text(r: &mut Rng) -> String {
    match r.n(16) {
        0 => "NULL".into(),
        1 => "'it''s'".into(),
        2 => "'a\\\\b\\n'".into(),
        3 => "'far too long for it'".into(),
        4 => "5".into(),
        _ => format!("'{}'", ["a", "b", "Bé", "", "zz "][r.n(5) as usize]),
    }
}

fn insert(r: &mut Rng, next: u64) -> String {
    let n = 1 + r.n(6);
    let rows = |f: &mut dyn FnMut(u64) -> String| (0..n).map(|i| format!("({})", f(i))).collect::<Vec<_>>().join(", ");
    match r.n(12) {
        0..=2 => format!("INSERT INTO plain (k, c) VALUES {}", rows(&mut |_| format!("{}, {}", number(r), text(r)))),
        3 => format!("INSERT INTO plain (id, k) VALUES {}", rows(&mut |_| format!("{}, 3", ["0", "NULL", "0", "'0'"][r.n(4) as usize]))),
        // Ids of the app's own: after all there are, among them, or in no order.
        4 | 5 => {
            let from = if r.n(3) > 0 { next + r.n(3) } else { r.n(next + 2) };
            format!("INSERT INTO plain (id, k, d) VALUES {}", rows(&mut |i| format!("{}, {}, {}", if r.n(25) == 0 { 0 } else { from + i * (1 + r.n(2)) }, number(r), ["1.25", "-1.25", "-0.005", "-2e1", "-1234567.89"][r.n(5) as usize])))
        }
        6 => format!("INSERT INTO bare VALUES {}", rows(&mut |_| format!("{}, {}", number(r), text(r)))),
        7 => format!("INSERT INTO own VALUES {}", rows(&mut |_| format!("'{}', 1", r.n(400)))),
        8 => format!("INSERT INTO uniq VALUES {}", rows(&mut |_| format!("{}, 'q'", r.n(300)))),
        9 => format!("INSERT INTO child (parent_id, n) VALUES {}", rows(&mut |_| format!("{}, 1", r.n(4)))),
        10 => format!("INSERT INTO made (n) VALUES {}", rows(&mut |_| number(r))),
        _ => format!("INSERT INTO checked (n) VALUES {}", rows(&mut |_| r.n(92).to_string())),
    }
}

const ALL: [&str; 8] = ["plain", "bare", "own", "uniq", "parent", "child", "made", "checked"];

fn rows_of(d: &mut Db) -> Vec<String> {
    let mut v: Vec<String> = ALL.iter().map(|t| said(run(d, 9, &format!("SELECT * FROM {t}")))).collect();
    // By an index, and by the totals kept.
    v.push(said(run(d, 9, "SELECT id FROM plain WHERE k = 3 ORDER BY id")));
    v.push(said(run(d, 9, "SELECT COUNT(*), SUM(k), COUNT(d), SUM(d) FROM plain")));
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
    v
}

#[test]
fn it_comes_to_what_the_ordinary_way_does() {
    let mut took = 0;
    for seed in 1..=40u64 {
        let (new, old) = (Shared::default(), Shared::default());
        let (mut a, mut b) = (open(&new), open(&old));
        b.set_batches(false);
        for d in [&mut a, &mut b] {
            d.execute_all(TABLES).unwrap();
            d.set_zero_is_next(seed % 2 == 0);
        }
        let before = a.batches();
        let r = &mut Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut next = 1;
        for i in 0..90 {
            let q = match r.n(14) {
                0 => format!("DELETE FROM plain WHERE id > {}", r.n(next + 1)),
                1 => format!("UPDATE plain SET k = k + 1 WHERE id = {}", r.n(next + 1)),
                2 if i > 40 => "ALTER TABLE plain AUTO_INCREMENT = 5000".into(),
                _ => insert(r, next),
            };
            let (x, y) = (said(run(&mut a, 1, &q)), said(run(&mut b, 1, &q)));
            assert_eq!(x, y, "seed {seed}: {q}");
            if let Ok(Output::Rows { rows, .. }) = run(&mut a, 1, "SELECT COALESCE(MAX(id), 0) FROM plain") {
                if let Value::Int(n) = rows[0][0] {
                    next = n as u64 + 1;
                }
            }
        }
        took += a.batches() - before;
        assert_eq!(b.batches(), 0);
        let want = rows_of(&mut b);
        assert_eq!(rows_of(&mut a), want, "seed {seed}");
        // The log says the same, whoever wrote it.
        assert_eq!(new.0.lock().unwrap().bytes, old.0.lock().unwrap().bytes, "seed {seed}");
        assert_eq!(rows_of(&mut open(&new)), want, "seed {seed}: opened again");
    }
    assert!(took > 300, "{took} of 3,600 statements had the shorter way");
}

/// What a real MySQL 9.5 gave for the same statements in the same order, 29 December 2026.
#[test]
fn the_id_given_back_is_the_first_one_made() {
    for batches in [true, false] {
        let mut d = Db::in_memory();
        d.set_batches(batches);
        d.set_zero_is_next(true);
        d.execute_all("CREATE TABLE lid (id INT PRIMARY KEY AUTO_INCREMENT, n INT)").unwrap();
        for (q, want) in [
            ("(n) VALUES (1)", 1),
            ("(n) VALUES (1),(2),(3)", 2),
            ("(id,n) VALUES (0,1),(0,2),(0,3)", 5),
            ("(id,n) VALUES (100,1)", 100),
            ("(id,n) VALUES (200,1),(201,2)", 201),
            ("(id,n) VALUES (NULL,1),(300,2),(NULL,3)", 202),
            ("(id,n) VALUES (400,1),(NULL,2),(NULL,3)", 401),
        ] {
            match run(&mut d, 1, &format!("INSERT INTO lid {q}")).unwrap() {
                Output::Done { last_id, .. } => assert_eq!(last_id, Some(want), "{q}, {batches}"),
                o => panic!("{o:?}"),
            }
        }
        match run(&mut d, 1, "INSERT IGNORE INTO lid (id, n) VALUES (1, 1), (NULL, 2), (NULL, 3)").unwrap() {
            Output::Done { affected: 2, last_id: Some(403), .. } => {}
            o => panic!("{o:?}"),
        }
    }
}

#[test]
fn it_waits_for_who_holds_its_rows() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE t (n INT); CREATE TABLE o (n INT); INSERT INTO t (n) VALUES (1), (2)").unwrap();
    let many = "INSERT INTO t (n) VALUES (5), (6), (7)";
    let took = |d: &mut Db, q: &str| {
        let was = d.batches();
        let r = run(d, 1, q);
        (d.batches() - was, r)
    };
    // One who read the whole table to change it: no row may come into it.
    run(&mut d, 2, "BEGIN").unwrap();
    d.run_as(2, parse("SELECT n FROM t WHERE n > 0").unwrap().remove(0), true).unwrap();
    assert!(matches!(took(&mut d, many), (0, Err(Error::Blocked(on))) if on == [2]));
    assert_eq!(took(&mut d, "INSERT INTO o (n) VALUES (1), (2)").0, 1, "another table is free");
    run(&mut d, 2, "COMMIT").unwrap();
    // One who took a later id and may give it back: beside it, as ever.
    run(&mut d, 2, "BEGIN").unwrap();
    run(&mut d, 2, "INSERT INTO t (n) VALUES (3)").unwrap();
    let (n, r) = took(&mut d, many);
    assert_eq!((n, said(r)), (1, "Done { affected: 3, last_id: Some(4), matched: 3 }".into()));
    assert!(matches!(took(&mut d, "INSERT INTO t (id, n) VALUES (3, 1), (4, 1)"), (0, Err(_))));
    run(&mut d, 2, "ROLLBACK").unwrap();
    assert_eq!(said(run(&mut d, 1, "SELECT id FROM t ORDER BY id")).matches("Int(").count(), 5);
    // In a transaction of its own it is part of it.
    run(&mut d, 1, "BEGIN").unwrap();
    assert_eq!(took(&mut d, many).0, 0);
    run(&mut d, 1, "ROLLBACK").unwrap();
    assert_eq!(said(run(&mut d, 1, "SELECT id FROM t ORDER BY id")).matches("Int(").count(), 5);
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
}

#[test]
fn it_is_all_or_nothing() {
    let log = Shared::default();
    let mut d = open(&log);
    d.execute_all("CREATE TABLE t (n INT, s TEXT, KEY (n)); INSERT INTO t (n, s) VALUES (1, 'a'), (2, 'b')").unwrap();
    let before = log.0.lock().unwrap().bytes.clone();
    let count = |d: &mut Db| said(run(d, 1, "SELECT COUNT(*), MAX(id), SUM(n) FROM t"));
    let two = count(&mut d);
    // Refused by the log: nothing is there, and no id is lost.
    log.0.lock().unwrap().fail_append_after = Some(40);
    assert!(matches!(run(&mut d, 1, "INSERT INTO t (n, s) VALUES (3, 'c'), (4, 'd')"), Err(Error::Log(_))));
    assert_eq!(count(&mut d), two);
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
    let mut d = on(&before);
    let was = d.batches();
    let shared = Shared(Arc::new(Mutex::new(Mem { bytes: before.clone(), ..Mem::default() })));
    let mut e = open(&shared);
    for x in [&mut d, &mut e] {
        assert_eq!(said(run(x, 1, "INSERT INTO t (n, s) VALUES (3, 'c'), (4, 'd')")), "Done { affected: 2, last_id: Some(3), matched: 2 }");
    }
    assert_eq!(d.batches(), was + 1);
    let four = count(&mut e);
    assert_ne!(four, two);
    // Cut anywhere, the log gives all of it or none.
    let whole = shared.0.lock().unwrap().bytes.clone();
    for cut in before.len()..=whole.len() {
        let mut x = on(&whole[..cut]);
        assert_eq!(count(&mut x), if cut == whole.len() { &four } else { &two }.as_str(), "cut at {cut}");
        x.check_kept().unwrap();
    }
}

#[test]
fn the_size_limit_holds_for_it() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE t (s TEXT)").unwrap();
    d.set_size_limit(Some(10_000));
    let rows = |n: usize| format!("INSERT INTO t (s) VALUES {}", vec![format!("('{}')", "x".repeat(984)); n].join(","));
    assert!(run(&mut d, 1, &rows(9)).is_ok());
    assert_eq!(d.batches(), 1);
    assert!(matches!(run(&mut d, 1, &rows(2)), Err(Error::Full(_))));
    assert_eq!(d.batches(), 1);
    run(&mut d, 1, "DELETE FROM t WHERE id > 2").unwrap();
    // What it put in was counted: exactly 8 more fit.
    assert!(matches!(run(&mut d, 1, &rows(9)), Err(Error::Full(_))));
    assert!(run(&mut d, 1, &rows(8)).is_ok());
    assert_eq!(d.batches(), 2);
    // What an open transaction took out may come back: no room yet.
    run(&mut d, 2, "BEGIN").unwrap();
    run(&mut d, 2, "DELETE FROM t WHERE id > 1").unwrap();
    assert!(matches!(run(&mut d, 1, &rows(2)), Err(Error::Full(_))));
    run(&mut d, 2, "COMMIT").unwrap();
    assert!(run(&mut d, 1, &rows(9)).is_ok());
    assert_eq!(d.batches(), 3);
}

/// It is made ready with no hold on the database: whatever changed until it
/// has it is seen then.
#[test]
fn what_changed_since_it_was_made_ready_is_seen() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE t (n INT NOT NULL, s TEXT); INSERT INTO t (n) VALUES (1)").unwrap();
    let ready = |d: &Db, q: &str| {
        let stmt = parse(q).unwrap().remove(0);
        d.batch_for(1, &stmt).and_then(|b| b.make(&stmt, true)).expect("a plain one")
    };
    let many = "INSERT INTO t (n) VALUES (8), (9)";
    for change in ["CREATE UNIQUE INDEX u ON t (n)", "ALTER TABLE t DROP COLUMN s", "DROP TABLE t"] {
        let b = ready(&d, many);
        d.execute_all(change).unwrap();
        assert!(d.put_batch(1, b).is_none(), "{change}");
        d.execute_all("DROP TABLE IF EXISTS t; CREATE TABLE t (n INT NOT NULL, s TEXT); INSERT INTO t (n) VALUES (1)").unwrap();
    }
    // Rows that came meanwhile only move its ids on; ids it was given may be taken now.
    let (b, own) = (ready(&d, many), ready(&d, "INSERT INTO t (id, n) VALUES (3, 8), (4, 9)"));
    d.execute_all("INSERT INTO t (n) VALUES (2), (3)").unwrap();
    assert!(d.put_batch(1, own).is_none());
    assert_eq!(said(d.put_batch(1, b).unwrap()), "Done { affected: 2, last_id: Some(4), matched: 2 }");
    // A transaction begun meanwhile, on this connection or holding the table.
    let b = ready(&d, many);
    run(&mut d, 1, "BEGIN").unwrap();
    assert!(d.put_batch(1, b).is_none());
    run(&mut d, 1, "ROLLBACK").unwrap();
    let b = ready(&d, many);
    run(&mut d, 2, "BEGIN").unwrap();
    d.run_as(2, parse("SELECT n FROM t").unwrap().remove(0), true).unwrap();
    assert!(d.put_batch(1, b).is_none());
    assert_eq!(said(run(&mut d, 2, "SELECT COUNT(*) FROM t")).matches("Int(5)").count(), 1);
}

#[test]
fn an_index_made_from_many_rows_is_right() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE p (n INT, s TEXT); CREATE TABLE c IN p (n INT)").unwrap();
    let r = &mut Rng(77);
    let rows: Vec<String> = (0..500).map(|_| if r.n(9) == 0 { "(NULL, 'z')".into() } else { format!("({}, 'v{}')", r.n(60), r.n(9)) }).collect();
    d.execute_all(&format!("INSERT INTO p (n, s) VALUES {}", rows.join(","))).unwrap();
    d.execute_all("INSERT INTO c (p_id, n) VALUES (3, 30), (1, 10), (2, 10), (1, 5)").unwrap();
    d.execute_all("CREATE INDEX a ON p (n); CREATE INDEX b ON p (s, n); CREATE INDEX e ON c (n)").unwrap();
    d.check_indexes().unwrap();
    // One that can't be unique names the first row that repeats a value; NULLs don't.
    let no = said(run(&mut d, 1, "CREATE UNIQUE INDEX u ON c (n)"));
    assert!(no.contains("10 is in more than one row"), "{no}");
    d.execute_all("DELETE FROM p WHERE id > 40; DELETE FROM p WHERE n IS NOT NULL; INSERT INTO p (n) VALUES (4), (5), (6)").unwrap();
    d.execute_all("CREATE UNIQUE INDEX u ON p (n)").unwrap();
    assert!(run(&mut d, 1, "INSERT INTO p (n) VALUES (5)").is_err());
    d.check_indexes().unwrap();
}

/// A change to every row is one rule, and whether it fits is judged by the
/// least and the most a column holds: what came in many rows counts.
#[test]
fn a_change_to_every_row_knows_what_was_put_in() {
    for (extreme, change, too_much) in [("2147483600", "n = n + 100", "UPDATE t SET n = n + 2147483645"), ("-2147483600", "n = n - 100", "UPDATE t SET n = n - 2147483655")] {
        for batches in [true, false] {
            let mut d = Db::in_memory();
            d.set_batches(batches);
            let many = |n: &str| format!("INSERT INTO t (n) VALUES {}", vec![format!("({n})"); 2000].join(","));
            d.execute_all("CREATE TABLE t (n INT NOT NULL)").unwrap();
            d.execute_all(&many("5")).unwrap();
            // Refused, and from here on it is known what the column holds.
            assert!(run(&mut d, 1, too_much).is_err());
            d.execute_all(&many(extreme)).unwrap();
            assert_eq!(d.batches(), if batches { 2 } else { 0 });
            let before = said(run(&mut d, 1, "SELECT MIN(n), MAX(n), SUM(n) FROM t"));
            let no = run(&mut d, 1, &format!("UPDATE t SET {change}"));
            assert!(no.is_err(), "{change}, {batches}: {no:?}");
            assert_eq!(said(run(&mut d, 1, "SELECT MIN(n), MAX(n), SUM(n) FROM t")), before);
            d.check_kept().unwrap();
        }
    }
}

/// A number below nothing is a plain value too: loads are full of them.
#[test]
fn numbers_below_nothing_go_the_short_way() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE t (n BIGINT, m DECIMAL(8,3), f DOUBLE, u INT UNSIGNED)").unwrap();
    d.execute_all("INSERT INTO t VALUES (-5, -1.250, -73.98, 1), (-9223372036854775807, -0, -0.5, -0), (7, NULL, 0.1, 3)").unwrap();
    assert_eq!(d.batches(), 1);
    assert_eq!(said(run(&mut d, 1, "SELECT COUNT(*) FROM t WHERE (n = -5 AND m = -1.25 AND f = -73.98) OR (n = -9223372036854775807 AND m = 0 AND f = -0.5 AND u = 0)")).matches("Int(2)").count(), 1);
    assert!(run(&mut d, 1, "INSERT INTO t (u) VALUES (1), (-1)").is_err());
    assert_eq!(said(run(&mut d, 1, "SELECT COUNT(*) FROM t")).matches("Int(3)").count(), 1);
    d.check_kept().unwrap();
}

/// Values standing alone are read without the rest of the reader.
#[test]
fn values_are_read_as_ever() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE t (s TEXT, n DOUBLE)").unwrap();
    d.execute_all(r#"INSERT INTO t VALUES ('a,b)', 1), ("it's", 1e2), ('it''s', -1), ('\'\\\n\t\%', (2)), ('', 1 + 1), ('é''é', 0.5), (NULL, NULL), ("say ""hi""", 3)"#).unwrap();
    let Ok(Output::Rows { rows, .. }) = run(&mut d, 1, "SELECT s, n FROM t ORDER BY id") else { panic!() };
    let got: Vec<(Option<&str>, Option<f64>)> = rows.iter().map(|r| (if let Value::Text(s) = &r[0] { Some(s.as_str()) } else { None }, if let Value::Double(n) = r[1] { Some(n) } else { None })).collect();
    assert_eq!(got, [(Some("a,b)"), Some(1.0)), (Some("it's"), Some(100.0)), (Some("it's"), Some(-1.0)), (Some("'\\\n\t\\%"), Some(2.0)), (Some(""), Some(2.0)), (Some("é'é"), Some(0.5)), (None, None), (Some("say \"hi\""), Some(3.0))]);
    for bad in ["INSERT INTO t VALUES ('a", "INSERT INTO t VALUES ('a\\", "INSERT INTO t VALUES ('a''", "INSERT INTO t VALUES ('a',)", "INSERT INTO t VALUES ('a' 1)"] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}
