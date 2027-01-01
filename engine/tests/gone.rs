//! A DELETE of one row by its id through what is kept for its shape
//! does what the DELETE does. Two databases get the same statements, one that
//! keeps plans and one that doesn't.

use beenga_engine::sql::{parse, shaped, Stmt};
use beenga_engine::{Db, Error, Mem, Output};

fn db(keeping: bool) -> Db {
    let mut d = Db::open_on(Box::new(Mem::default())).unwrap().0;
    d.set_keeping(keeping);
    d
}

fn run(d: &mut Db, c: u64, sql: &str) -> Result<Output, Error> {
    match shaped(sql) {
        Some(s) => d.run_kept(c, s.stmt, false, Some(&s.fill)),
        None => d.run_as(c, parse(sql).unwrap().remove(0), false),
    }
}

fn said(r: Result<Output, Error>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("refused: {e:?}"),
    }
}

/// Whether the last statement was a DELETE run the short way.
fn short(d: &mut Db) -> bool {
    matches!(d.litter(), Some(Stmt::Delete { .. }))
}

fn checked() -> bool {
    std::env::var("BEENGA_KEPT_CHECK").is_ok_and(|v| v == "1")
}

const TABLES: [&str; 9] = [
    "CREATE TABLE shop (name TEXT)",
    "CREATE TABLE item IN shop (n INT NOT NULL, code INT, tag TEXT, INDEX by_n (n), UNIQUE INDEX by_code (code))",
    "CREATE TABLE part IN item (n INT NOT NULL)",
    "CREATE TABLE plain (n INT NOT NULL, code INT, tag TEXT, INDEX by_n (n), UNIQUE INDEX by_code (code))",
    "CREATE TABLE tag (name TEXT)",
    "CREATE TABLE sale IN shop ALSO tag (n INT)",
    "CREATE TABLE tree (n INT, up_id INT, FOREIGN KEY (up_id) REFERENCES tree (id) ON DELETE CASCADE)",
    "CREATE TABLE word (w INT NOT NULL, UNIQUE INDEX by_w (w))",
    "CREATE TABLE uses (word_w INT, FOREIGN KEY (word_w) REFERENCES word (w) ON DELETE SET NULL)",
];
const NAMES: [&str; 9] = ["shop", "item", "part", "plain", "tag", "sale", "tree", "word", "uses"];
/// Tables whose rows no other row can be owned by or name.
const ALONE: [&str; 4] = ["part", "plain", "sale", "uses"];

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

fn insert(t: &str, r: &mut Rng) -> String {
    let (a, b, n) = (r.below(8) + 1, r.below(12) + 1, r.below(50));
    match t {
        "shop" | "tag" => format!("INSERT INTO {t} (name) VALUES ('x{n}')"),
        "item" => format!("INSERT INTO item (shop_id, n, code, tag) VALUES ({a}, {n}, {}, 't')", r.below(500)),
        "part" => format!("INSERT INTO part (item_id, n) VALUES ({b}, {n})"),
        "plain" => format!("INSERT INTO plain (n, code, tag) VALUES ({n}, {}, 't')", r.below(500)),
        "sale" => format!("INSERT INTO sale (shop_id, tag_id, n) VALUES ({a}, {b}, {n})"),
        "tree" if n < 15 => format!("INSERT INTO tree (n, up_id) VALUES ({n}, NULL)"),
        "tree" => format!("INSERT INTO tree (n, up_id) VALUES ({n}, {b})"),
        "word" => format!("INSERT INTO word (w) VALUES ({})", r.below(60)),
        _ => format!("INSERT INTO uses (word_w) VALUES ({})", r.below(60)),
    }
}

fn all(d: &mut Db) -> Vec<String> {
    let mut l: Vec<String> = NAMES.iter().map(|t| said(run(d, 99, &format!("SELECT * FROM {t} ORDER BY id")))).collect();
    l.extend(["SELECT COUNT(*), SUM(n) FROM plain", "SELECT shop_id, COUNT(*), SUM(n) FROM item GROUP BY shop_id ORDER BY shop_id", "SELECT COUNT(*) FROM plain WHERE n > 10", "SELECT COUNT(*), SUM(n) FROM part"].iter().map(|q| said(run(d, 99, q))));
    l
}

/// Four connections with transactions of their own delete, add and change at
/// random: each statement gives the same on both, a refusal or a wait too,
/// and so do all the rows, and the rows the log gives again.
#[test]
fn a_delete_by_id_is_the_delete_whatever_else_goes_on() {
    let (mut shorts, mut waits, mut keys) = (0, 0, 0);
    for seed in 1..=24u64 {
        let mut r = Rng(seed * 0x9e37_79b9_7f4a_7c15);
        let (mut a, mut b) = (db(true), db(false));
        // Additions kept apart need kept plans: with them the two would wait at different times.
        a.set_adds(false);
        b.set_adds(false);
        for s in TABLES {
            assert_eq!(said(run(&mut a, 0, s)), said(run(&mut b, 0, s)));
        }
        let mut open = [false; 4];
        for step in 0..2500 {
            let c = r.below(4);
            let t = NAMES[r.below(9) as usize];
            let id = r.below(40) + 1;
            let s = match r.below(20) {
                _ if step < 250 => insert(NAMES[step / 28 % 9], &mut r),
                0..=5 => insert(t, &mut r),
                6..=11 => format!("DELETE FROM {t} WHERE id = {id}"),
                12 => format!("DELETE FROM plain WHERE id = {id} AND n > {}", r.below(50)),
                13 => format!("DELETE FROM item WHERE id = {id} AND shop_id = {}", r.below(8) + 1),
                14 | 15 => format!("UPDATE {} SET n = n + 1 WHERE id = {id}", ["plain", "item", "part"][r.below(3) as usize]),
                16 => format!("UPDATE plain SET n = 5 WHERE n = {}", r.below(50)),
                17 if !open[c as usize] => "BEGIN".into(),
                17 | 18 if open[c as usize] => "COMMIT".into(),
                19 if open[c as usize] => "ROLLBACK".into(),
                _ => format!("SELECT * FROM {t} WHERE id = {id}"),
            };
            let (x, y) = (said(run(&mut a, c, &s)), said(run(&mut b, c, &s)));
            assert_eq!(x, y, "seed {seed}, step {step}, connection {c}: {s}");
            let was_short = short(&mut a);
            assert!(!short(&mut b));
            if was_short {
                shorts += 1;
                assert!(ALONE.iter().any(|t| s.contains(&format!("FROM {t} "))), "{s}");
            }
            waits += (s.starts_with("DELETE") && x.contains("Blocked")) as u32;
            keys += (s.starts_with("DELETE") && x.contains("1451")) as u32;
            match s.as_str() {
                "BEGIN" => open[c as usize] = true,
                "COMMIT" | "ROLLBACK" if !x.contains("Blocked") => open[c as usize] = false,
                _ => {}
            }
            if step % 250 == 0 {
                assert_eq!(all(&mut a), all(&mut b), "seed {seed}, step {step}");
            }
        }
        for c in 0..4 {
            if open[c as usize] {
                assert_eq!(said(run(&mut a, c, "ROLLBACK")), said(run(&mut b, c, "ROLLBACK")));
            }
        }
        let rows = all(&mut a);
        assert_eq!(rows, all(&mut b));
        let mut again = Db::open_on(a.into_medium().unwrap()).unwrap().0;
        assert_eq!(all(&mut again), rows, "from the log");
    }
    assert!(waits > 50 && keys > 50, "{waits} waited, {keys} were refused for a key");
    assert!(checked() || shorts > 300, "{shorts} the short way");
}

/// A new table IN it, ALSO linked to it or with a key on it ends the short
/// way, and what it owns or is named by is minded from then on.
#[test]
fn a_new_table_that_names_it_ends_the_short_way() {
    for (made, row, gone) in [
        ("CREATE TABLE kid IN t (n INT)", "INSERT INTO kid (t_id, n) VALUES (9, 1)", true),
        ("CREATE TABLE kid (t_id INT, FOREIGN KEY (t_id) REFERENCES t (id) ON DELETE CASCADE)", "INSERT INTO kid (t_id) VALUES (9)", true),
        ("CREATE TABLE kid (t_id INT, FOREIGN KEY (t_id) REFERENCES t (id))", "INSERT INTO kid (t_id) VALUES (9)", false),
        ("CREATE TABLE kid (c INT, FOREIGN KEY (c) REFERENCES t (code))", "INSERT INTO kid (c) VALUES (90)", false),
        ("CREATE TABLE kid ALSO t (n INT)", "INSERT INTO kid (t_id, n) VALUES (9, 1)", false),
    ] {
        let mut d = db(true);
        run(&mut d, 0, "CREATE TABLE t (n INT, code INT, UNIQUE INDEX by_code (code))").unwrap();
        for i in 1..=9 {
            run(&mut d, 0, &format!("INSERT INTO t (n, code) VALUES (1, {})", i * 10)).unwrap();
        }
        for (id, way) in [(1, false), (2, true), (3, true), (3, true)] {
            run(&mut d, 0, &format!("DELETE FROM t WHERE id = {id}")).unwrap();
            assert_eq!(short(&mut d), way && !checked(), "{id}");
        }
        run(&mut d, 0, made).unwrap_or_else(|e| panic!("{made}: {e}"));
        run(&mut d, 0, row).unwrap();
        for id in [4, 5] {
            run(&mut d, 0, &format!("DELETE FROM t WHERE id = {id}")).unwrap();
            assert!(!short(&mut d), "{made}");
        }
        let r = run(&mut d, 0, "DELETE FROM t WHERE id = 9");
        assert_eq!(r.is_ok(), gone, "{made}: {r:?}");
        let left = said(run(&mut d, 0, "SELECT COUNT(*) FROM kid"));
        assert!(left.contains(if gone { "Int(0)" } else { "Int(1)" }), "{made}: {left}");
        run(&mut d, 0, "DROP TABLE kid").unwrap();
        run(&mut d, 0, "DELETE FROM t WHERE id = 6").unwrap();
        run(&mut d, 0, "DELETE FROM t WHERE id = 7").unwrap();
        assert_eq!(short(&mut d), !checked(), "the short way again, once nothing names it");
    }
}

/// A row this transaction has only added to goes with what was added undone
/// or kept, as the transaction ends; a change that is refused until its own
/// additions are counted runs again, made from its shape.
#[test]
fn its_own_additions_are_counted_before_a_change_is_refused_or_made() {
    let mut d = db(true);
    run(&mut d, 0, "CREATE TABLE t (n INT NOT NULL, tag TEXT, CHECK (n >= 0))").unwrap();
    for _ in 0..4 {
        run(&mut d, 0, "INSERT INTO t (n, tag) VALUES (1, 'a')").unwrap();
    }
    let add = |id: u64| format!("UPDATE t SET n = n + 5 WHERE id = {id}");
    let take = |id: u64| format!("UPDATE t SET n = n - 4, tag = 'b' WHERE id = {id}");
    let seen = |d: &mut Db| said(run(d, 7, "SELECT n, tag FROM t WHERE id = 2"));
    for _ in 0..2 {
        run(&mut d, 0, &add(1)).unwrap();
        run(&mut d, 0, &take(1)).unwrap();
        run(&mut d, 0, "DELETE FROM t WHERE id = 3").unwrap();
    }
    assert!(run(&mut d, 0, &take(2)).is_err(), "1 - 4 is less than nothing");
    run(&mut d, 0, "BEGIN").unwrap();
    run(&mut d, 0, &add(2)).unwrap();
    assert_eq!(d.owed(), 1, "kept apart, or this tests nothing");
    run(&mut d, 0, &take(2)).unwrap();
    run(&mut d, 0, "COMMIT").unwrap();
    assert!(seen(&mut d).contains(r#"[Int(2), Text("b")]"#), "{}", seen(&mut d));
    for end in ["ROLLBACK", "COMMIT"] {
        run(&mut d, 0, "BEGIN").unwrap();
        run(&mut d, 0, &add(2)).unwrap();
        assert_eq!(d.owed(), 1);
        assert!(said(run(&mut d, 0, "DELETE FROM t WHERE id = 2")).contains("affected: 1"));
        assert!(said(run(&mut d, 0, "SELECT n FROM t WHERE id = 2")).contains("rows: []"), "gone for itself");
        assert!(seen(&mut d).contains(r#"[Int(2), Text("b")]"#), "still there for others");
        run(&mut d, 0, end).unwrap();
        assert_eq!(seen(&mut d).contains(r#"[Int(2), Text("b")]"#), end == "ROLLBACK", "{end}");
    }
}
