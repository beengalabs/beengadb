//! `id BETWEEN`, `k IN (...)` and `k < 5 OR k BETWEEN 7 AND 9` go straight to
//! their rows. Each answer is the one a read of every row gives: the same
//! condition with its columns hidden from the planner (`k + 0`).

use beenga_engine::db::Paging;
use beenga_engine::log::Disk;
use beenga_engine::*;

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn lines(d: &mut Db, q: &str) -> Vec<String> {
    ok(d, q).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn plan(d: &mut Db, q: &str) -> String {
    lines(d, &format!("EXPLAIN {q}")).join("\n")
}

fn read(d: &mut Db, q: &str) -> u64 {
    let l = lines(d, &format!("EXPLAIN ANALYZE {q}"));
    let last = l.last().unwrap();
    last.split(" rows given, ").nth(1).and_then(|x| x.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{last}"))
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// `alone`: nothing in it and in nothing. `top`: rows of `kid` lie among its
/// own. Ids have gaps; k repeats and is NULL now and then.
fn fill(d: &mut Db, n: u64) {
    ok(
        d,
        "CREATE TABLE alone (k INT, u INT UNSIGNED, s VARCHAR(10), d DATE, m DECIMAL(6,2), KEY ak (k), KEY au (u), KEY asx (s), KEY ad (d), KEY am (m, k));
         CREATE TABLE top (k INT, u INT UNSIGNED, s VARCHAR(10), d DATE, m DECIMAL(6,2), KEY tk (k), KEY tu (u), KEY ts (s), KEY td (d), KEY tm (m, k));
         CREATE TABLE kid IN top (k INT, u INT UNSIGNED, s VARCHAR(10), d DATE, m DECIMAL(6,2), KEY kk (k), KEY ku (u), KEY ks (s), KEY kd (d), KEY km (m, k))",
    );
    let mut r = Rng(0x9E3779B97F4A7C15);
    let mut row = |lead: String| {
        let k = if r.below(12) == 0 { "NULL".into() } else { (r.below(40) as i64 - 5).to_string() };
        format!("({lead}{k}, {}, '{}', '2026-01-{:02}', {}.{})", r.below(40), ["ann", "Bo", "cy", "10", "9"][r.below(5) as usize], r.below(28) + 1, r.below(20), r.below(4) * 25)
    };
    let mut id = 0;
    for t in ["alone", "top", "kid"] {
        let rows: Vec<String> = (0..n)
            .map(|i| {
                id += 1 + i % 3;
                row(if t == "kid" { format!("{id}, 0 + (SELECT MIN(id) FROM top WHERE id >= {}), ", 1 + i % n) } else { format!("{id}, ") })
            })
            .collect();
        id = 0;
        let cols = if t == "kid" { "id, top_id, k, u, s, d, m" } else { "id, k, u, s, d, m" };
        for some in rows.chunks(200) {
            ok(d, &format!("INSERT INTO {t} ({cols}) VALUES {}", some.join(", ")));
        }
    }
}

/// A condition as an app would write it, and the same with its columns hidden.
/// Most are on one column; some mix two, and some say what a row must not be.
fn condition(r: &mut Rng, top: u64) -> (String, String) {
    const COLS: [&str; 8] = ["id", "id", "k", "k", "u", "s", "d", "m"];
    let val = |r: &mut Rng, col: &str| match (col, r.below(14)) {
        (_, 0) => "NULL".to_string(),
        ("s", _) => ["'ann'", "'Bo'", "'cy'", "'10'", "'zz'", "''"][r.below(6) as usize].to_string(),
        ("d", _) => format!("'2026-01-{:02}'", r.below(28) + 1),
        (_, 1) => "-3".to_string(),
        (_, 2) => "7.5".to_string(),
        (_, 3) => "9000000000000000000".to_string(),
        ("id", _) => (r.below(top + 3)).to_string(),
        _ => r.below(40).to_string(),
    };
    let first = COLS[r.below(8) as usize];
    let (mut plain, mut hidden) = (Vec::new(), Vec::new());
    for _ in 0..1 + r.below(3) {
        let col = if r.below(5) == 0 { COLS[r.below(8) as usize] } else { first };
        let (a, b, c) = (val(r, col), val(r, col), val(r, col));
        let part = match r.below(18) {
            0..=4 => format!("@ BETWEEN {a} AND {b}"),
            5 | 6 => format!("@ IN ({a}, {b}, {c}, {a})"),
            7 | 8 => format!("(@ >= {a} AND @ < {b})"),
            9 | 10 => format!("@ > {a}"),
            11 | 12 => format!("{a} >= @"),
            13 => format!("@ = {a}"),
            14 => format!("@ NOT IN ({a}, {b})"),
            15 => format!("@ NOT BETWEEN {a} AND {b}"),
            16 => ["@ IS NULL", "@ IS NOT NULL"][r.below(2) as usize].to_string(),
            _ => [format!("@ <> {a}"), format!("NOT (@ > {a})"), format!("NOT (@ IN ({a}, {b}) OR @ > {c})")][r.below(3) as usize].clone(),
        };
        let h = match col {
            "s" => "CONCAT(s, '')".to_string(),
            "d" => "COALESCE(d, NULL)".to_string(),
            c => format!("({c} + 0)"),
        };
        hidden.push(part.replace('@', &h));
        plain.push(part.replace('@', col));
    }
    let how = if r.below(4) == 0 { " AND " } else { " OR " };
    let more = if r.below(3) == 0 { " AND (u + 0) % 2 = 0" } else { "" };
    (format!("({}){more}", plain.join(how)), format!("({}){more}", hidden.join(how)))
}

fn both_ways(d: &mut Db, seed: u64, times: u32, top: u64) {
    let mut r = Rng(seed);
    let (mut straight, mut some, mut shaped) = (0, 0, 0);
    for _ in 0..times {
        let t = ["alone", "top", "kid"][r.below(3) as usize];
        let (c, h) = condition(&mut r, top);
        let (what, order) = [
            ("id, k, s", ""),
            ("COUNT(*), SUM(k), MIN(m)", ""),
            ("DISTINCT s", " ORDER BY s"),
            ("id, d", " ORDER BY id LIMIT 7"),
            ("id, d", " ORDER BY id DESC LIMIT 5 OFFSET 3"),
            ("id", " ORDER BY k DESC, id LIMIT 9"),
        ][r.below(6) as usize];
        let (q, q2) = (format!("SELECT {what} FROM {t} WHERE {c}{order}"), format!("SELECT {what} FROM {t} WHERE {h}{order}"));
        match (d.execute_all(&q), d.execute_all(&q2)) {
            (Ok(_), Ok(_)) => {}
            // A condition one refuses, the other does.
            (Err(_), Err(_)) => continue,
            (a, b) => panic!("{q}\n{:?}\n{:?}", a.err(), b.err()),
        }
        let (mut a, mut b) = (lines(d, &q), lines(d, &q2));
        if order.is_empty() {
            a.sort();
            b.sort();
        }
        assert_eq!(a, b, "{q}\n{}", plan(d, &q));
        assert!(!plan(d, &q2).contains("range"), "the other way isn't a read of every row: {q2}");
        // As the server runs it: by the plan kept for its shape, first with
        // these values and then with others.
        for q in [q.clone(), q.replace('4', "6").replace('1', "2"), q.clone()] {
            let Some(x) = sql::shaped(&q) else { continue };
            shaped += 1;
            let (a, b) = (d.run_kept(1, x.stmt, false, Some(&x.fill)), d.execute(&q));
            assert_eq!(a.as_ref().ok().map(Output::rows), b.as_ref().ok().map(Output::rows), "by its shape: {q}");
        }
        let p = plan(d, &q);
        straight += (p.contains("a range") || p.contains("values or ranges")) as u32;
        some += !a.is_empty() as u32;
        if r.below(4) == 0 {
            let n = |d: &mut Db, c: &str| match d.execute(&format!("UPDATE {t} SET s = s WHERE {c}")) {
                Ok(Output::Done { matched, .. }) => Some(matched),
                _ => None,
            };
            assert_eq!(n(d, &c), n(d, &h), "UPDATE {t} WHERE {c}");
        }
    }
    assert!(shaped > times && d.kept_plans().0 > 20, "{shaped} ran by a shape, {:?} plans kept", d.kept_plans());
    assert!(straight > times / 4 && some > times / 3, "{straight} went straight to their rows, {some} found any, of {times}");
}

#[test]
fn answers_are_those_of_a_read_of_every_row() {
    let mut d = Db::in_memory();
    fill(&mut d, 300);
    both_ways(&mut d, 7, 1500, 600);
}

#[test]
fn and_in_a_table_large_enough_to_give_up_on_its_index() {
    let mut d = Db::in_memory();
    fill(&mut d, 4000);
    both_ways(&mut d, 11, 80, 8000);
}

#[test]
fn and_from_pages_on_disk_with_changes_over_them() {
    let dir = std::env::temp_dir().join(format!("beenga-spans-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        let log = dir.join("db.log");
        Db::open_paged(Paging { cache: 1 << 20, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
    };
    let mut d = open();
    fill(&mut d, 400);
    ok(&mut d, "CHECKPOINT");
    drop(d);
    let mut d = open();
    both_ways(&mut d, 13, 300, 800);
    // Over the pages: rows gone, changed and new.
    for t in ["alone", "kid"] {
        ok(&mut d, &format!("DELETE FROM {t} WHERE id % 5 = 0; UPDATE {t} SET k = k + 3 WHERE id % 7 = 0"));
    }
    ok(&mut d, "INSERT INTO alone (id, k, u, s) VALUES (5, 5, 5, 'cy'), (2000, 6, 6, 'ann')");
    both_ways(&mut d, 17, 600, 800);
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_the_rows_asked_for_are_read() {
    let mut d = Db::in_memory();
    fill(&mut d, 2000);
    for t in ["alone", "top", "kid"] {
        for (c, how, most) in [
            ("id BETWEEN 100 AND 199", "ids, a range", 100),
            ("id >= 100 AND id < 200", "ids, a range", 101),
            ("id BETWEEN 5 AND 9 OR id BETWEEN 50 AND 59", "ids, 2 values or ranges", 15),
            ("k IN (1, 2)", "2 values or ranges", 250),
            ("k BETWEEN 1 AND 2 OR k = 9", "2 values or ranges", 350),
            ("s = 'zz' OR s = 'yy'", "2 values or ranges", 0),
        ] {
            let q = format!("SELECT k FROM {t} WHERE {c}");
            let p = plan(&mut d, &q);
            assert!(p.contains(how), "{q}\n{p}");
            assert!(read(&mut d, &q) <= most, "{q} read {}", read(&mut d, &q));
        }
        // Nothing is between NULL and 3, and no id is below 0.
        for (c, most) in [("k BETWEEN NULL AND 3 OR k BETWEEN 9 AND NULL", 0), ("id BETWEEN NULL AND 900", 0), ("id <= -1", 0), ("id BETWEEN -9 AND -1", 0), ("id BETWEEN -9 AND 3", 3)] {
            // From the index alone, and with the rows themselves.
            for what in ["k", "*"] {
                let q = format!("SELECT {what} FROM {t} WHERE {c}");
                assert!(read(&mut d, &q) <= most, "{q} read {}", read(&mut d, &q));
            }
        }
        // Most of the table: read as it lies, not row by row.
        let all = lines(&mut d, &format!("SELECT COUNT(*) FROM {t}")).remove(0);
        let p = plan(&mut d, &format!("SELECT s FROM {t} WHERE k BETWEEN -5 AND 30 OR k = 33"));
        assert!(p.contains(&format!("({all} of {all} rows)")), "{p}");
        // Pages of a list, from an id on.
        for q in [format!("SELECT id FROM {t} WHERE id > 1500 ORDER BY id LIMIT 10"), format!("SELECT id FROM {t} WHERE id < 1500 ORDER BY id DESC LIMIT 10")] {
            assert_eq!(lines(&mut d, &q).len(), 10);
            assert!(read(&mut d, &q) <= 16, "{q} read {}", read(&mut d, &q));
        }
    }
}

#[test]
fn a_row_another_adds_to_a_span_is_met() {
    let mut d = Db::in_memory();
    // By itself its ids are read as a run; with another table in it, one by one.
    a_row_is_met(&mut d);
    ok(&mut d, "DROP TABLE t; CREATE TABLE t (k INT, KEY tk (k)); CREATE TABLE in_it IN t (n INT)");
    a_row_is_met(&mut d);
}

fn a_row_is_met(d: &mut Db) {
    ok(d, "CREATE TABLE IF NOT EXISTS t (k INT, KEY tk (k)); INSERT INTO t (id, k) VALUES (1, 1), (5, 5), (9, 9), (30, 30)");
    // What a read is found to meet: with this off it waits for it.
    d.set_past(false);
    let run = |d: &mut Db, c: u64, q: &str, lock: bool| {
        let s = sql::parse(q).unwrap().remove(0);
        d.run_as(c as _, s, lock)
    };
    for (cond, within, outside) in [("id BETWEEN 2 AND 12 OR id BETWEEN 90 AND 95", "(7, 100)", "(20, 100)"), ("id BETWEEN 2 AND 12", "(7, 100)", "(20, 100)"), ("k IN (5, 7)", "(21, 7)", "(22, 8)"), ("k = 7 OR k BETWEEN 40 AND 50", "(23, 44)", "(24, 60)")] {
        // Read for update: a row that would join it waits.
        run(d, 1, "BEGIN", false).unwrap();
        run(d, 1, &format!("SELECT id FROM t WHERE {cond}"), true).unwrap();
        assert!(matches!(run(d, 2, &format!("INSERT INTO t (id, k) VALUES {within}"), false), Err(Error::Blocked(_))), "{cond}");
        d.stop_waiting(2);
        run(d, 1, "ROLLBACK", false).unwrap();
        // A plain read meets another's row only if it's in one of its spans.
        for (row, waits) in [(within, true), (outside, false)] {
            run(d, 1, "BEGIN", false).unwrap();
            run(d, 1, &format!("INSERT INTO t (id, k) VALUES {row}"), false).unwrap();
            let read = d.read_as(2, &sql::parse(&format!("SELECT id FROM t WHERE {cond}")).unwrap().remove(0));
            assert_eq!(read.is_none(), waits, "{cond}, {row}");
            run(d, 1, "ROLLBACK", false).unwrap();
        }
    }
}

#[test]
fn a_plan_by_spans_is_kept_for_its_shape() {
    let mut d = Db::in_memory();
    fill(&mut d, 300);
    for (n, c) in ["id BETWEEN 5 AND 9", "id BETWEEN 5 AND 9 OR id BETWEEN 20 AND 29", "k IN (1, 2)", "k > 3 OR k BETWEEN 1 AND 2", "id > 7"].iter().enumerate() {
        for q in [format!("SELECT u FROM alone WHERE {c}"), format!("SELECT u FROM alone WHERE {}", c.replace('2', "8"))] {
            let x = sql::shaped(&q).unwrap();
            assert_eq!(d.run_kept(1, x.stmt, false, Some(&x.fill)).unwrap().rows(), d.execute(&q).unwrap().rows(), "{q}");
        }
        assert_eq!(d.kept_plans(), (n + 1, 0), "{c}");
    }
}
