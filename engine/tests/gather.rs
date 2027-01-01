//! A query that can takes what it needs and lets the database go.
//! What it answers is what `read_kept` answers, as of when it was gathered.

use beenga_engine::db::{Gathered, Paging};
use beenga_engine::log::Disk;
use beenga_engine::sql::{parse, shaped};
use beenga_engine::{Db, Error, Flush, Output};

#[track_caller]
fn ok(d: &mut Db, c: u64, q: &str) -> Output {
    let s = parse(q).unwrap_or_else(|e| panic!("{q}: {e}")).remove(0);
    d.run_as(c, s, false).unwrap_or_else(|e| panic!("{q}: {e}"))
}
fn show(o: &Output) -> Vec<String> {
    o.rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}
fn gather(d: &Db, c: u64, q: &str) -> Option<Gathered> {
    match shaped(q) {
        Some(s) => d.gather(c, &s.stmt, Some(&s.fill)),
        None => d.gather(c, &parse(q).unwrap()[0], None),
    }
}

fn filled(mut d: Db) -> Db {
    ok(&mut d, 1, "CREATE TABLE team (name TEXT)");
    ok(&mut d, 1, "CREATE TABLE member IN team (pts INT, Nick VARCHAR(20), KEY by_pts (pts))");
    ok(&mut d, 1, "CREATE TABLE item (n INT, t TEXT, KEY by_n (n))");
    ok(&mut d, 1, "INSERT INTO team (name) VALUES ('a'), ('b')");
    let l: Vec<String> = (0..60).map(|i| format!("({}, {}, 'm{}')", 1 + i % 2, i % 10, i % 7)).collect();
    ok(&mut d, 1, &format!("INSERT INTO member (team_id, pts, nick) VALUES {}", l.join(",")));
    let l: Vec<String> = (0..12_000).map(|i| format!("({}, 't{}')", i % 100, i % 13)).collect();
    ok(&mut d, 1, &format!("INSERT INTO item (n, t) VALUES {}", l.join(",")));
    d
}

/// Queries that are gathered.
const APART: [&str; 9] = [
    "SELECT t FROM item WHERE id BETWEEN 100 AND 199",
    "SELECT SUM(n) FROM item WHERE id BETWEEN 100 AND 199",
    "SELECT t FROM item WHERE id BETWEEN 100 AND 199 ORDER BY t",
    "SELECT DISTINCT t FROM item WHERE id BETWEEN 100 AND 199 ORDER BY t",
    "SELECT id, t FROM item WHERE n = 5 AND t LIKE '%1%'",
    "SELECT id FROM item WHERE n IN (3, 4) AND id < 500",
    "SELECT id FROM item WHERE id IN (7, 3, 11999, 5)",
    "SELECT Nick, COUNT(*) FROM member WHERE pts BETWEEN 2 AND 6 GROUP BY nick HAVING COUNT(*) > 2 ORDER BY nick",
    "SELECT CASE WHEN n > 50 THEN UPPER(t) ELSE t END FROM item WHERE id BETWEEN 40 AND 60 ORDER BY n DESC LIMIT 5 OFFSET 2",
];

/// Queries that aren't: each needs more of the database, all of a table, or is answered already.
const WITH: [&str; 11] = [
    "SELECT t FROM item WHERE id = 5",
    "SELECT COUNT(*) FROM item WHERE t = 't1'",
    "SELECT SUM(pts) FROM member WHERE team_id = 1",
    "SELECT COUNT(*) FROM item",
    "SELECT id FROM item WHERE id > 5 ORDER BY id LIMIT 3",
    "SELECT m.id, t.name FROM member m JOIN team t ON t.id = m.team_id WHERE m.pts = 3",
    "SELECT id FROM item WHERE n = 5 AND id IN (SELECT id FROM member)",
    "SELECT id, (SELECT COUNT(*) FROM team) FROM item WHERE n = 5",
    "SELECT DATABASE() FROM item WHERE id BETWEEN 1 AND 2",
    "SELECT id, RAND() FROM item WHERE id BETWEEN 1 AND 2",
    // Over the most rows that are gathered.
    "SELECT t FROM item WHERE id BETWEEN 1 AND 10500",
];

fn stays_as_it_was(mut d: Db) {
    for q in WITH {
        assert!(gather(&d, 2, q).is_none(), "{q}");
    }
    let took: Vec<_> = APART.iter().map(|q| (gather(&d, 2, q).unwrap_or_else(|| panic!("{q}: not gathered")), show(&ok(&mut d, 3, q)), *q)).collect();
    // Now everything they read goes, the tables too.
    let before = show(&ok(&mut d, 3, "SELECT COUNT(*) FROM item"));
    ok(&mut d, 1, "UPDATE item SET t = 'gone', n = n + 1 WHERE id < 6000");
    ok(&mut d, 1, "DELETE FROM member WHERE id > 10");
    ok(&mut d, 1, "DROP TABLE item");
    ok(&mut d, 1, "DROP TABLE member");
    assert_eq!(before, ["12000"]);
    drop(d);
    for (g, want, q) in took {
        assert!(!want.is_empty(), "{q}");
        assert_eq!(show(&g.finish().unwrap()), want, "{q}");
    }
}

#[test]
fn a_gathered_query_needs_nothing_more() {
    stays_as_it_was(filled(Db::in_memory()));
}

#[test]
fn the_same_from_pages() {
    let dir = std::env::temp_dir().join(format!("beenga-gather-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        let log = dir.join("db.log");
        Db::open_paged(Paging { cache: 1 << 20, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
    };
    let mut d = filled(open());
    ok(&mut d, 1, "CHECKPOINT");
    drop(d);
    stays_as_it_was(open());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The header as the query writes it, and an error the same as the usual way gives.
#[test]
fn headers_and_errors_are_the_same() {
    let mut d = filled(Db::in_memory());
    for q in ["SELECT NICK, pts AS Points, COUNT(*) FROM member WHERE pts BETWEEN 1 AND 3 GROUP BY nick, pts ORDER BY pts, nick", "SELECT * FROM member WHERE pts BETWEEN 1 AND 3"] {
        let Output::Rows { columns: want, .. } = ok(&mut d, 3, q) else { panic!() };
        let Output::Rows { columns, .. } = gather(&d, 2, q).expect(q).finish().unwrap() else { panic!() };
        assert_eq!(format!("{columns:?}"), format!("{want:?}"), "{q}");
    }
    let q = "SELECT n / (id - 105) FROM item WHERE id BETWEEN 100 AND 110";
    let want = d.run_as(3, parse(q).unwrap().remove(0), false);
    let got = gather(&d, 2, q).expect(q).finish();
    assert_eq!(format!("{got:?}"), format!("{want:?}"));
    // Out of time: the clock started when it was gathered.
    d.set_time_limit(Some(std::time::Duration::from_millis(30)));
    let g = gather(&d, 2, "SELECT t FROM item WHERE id BETWEEN 1 AND 9000").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(40));
    assert!(matches!(g.finish(), Err(Error::TimedOut)));
}

/// Another's open transaction: what can be told row by row is taken away,
/// and with what can't, it isn't gathered.
#[test]
fn beside_an_open_transaction() {
    let mut d = filled(Db::in_memory());
    let q = "SELECT id, n, t FROM item WHERE id BETWEEN 10 AND 14";
    let was = show(&ok(&mut d, 3, q));
    for s in ["BEGIN", "UPDATE item SET n = 1000 WHERE id = 11", "DELETE FROM item WHERE id = 12", "UPDATE item SET n = 7 WHERE id = 500"] {
        ok(&mut d, 1, s);
    }
    let g = gather(&d, 2, q).unwrap();
    assert_ne!(show(&gather(&d, 1, q).unwrap().finish().unwrap()), was, "its own changes are there");
    ok(&mut d, 1, "COMMIT");
    assert_eq!(show(&g.finish().unwrap()), was);
    assert_ne!(show(&gather(&d, 2, q).unwrap().finish().unwrap()), was);
    for s in ["UPDATE item SET n = n + 1", "CREATE INDEX x ON member (nick)"] {
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, s);
        assert!(gather(&d, 2, q).is_none(), "{s}");
        ok(&mut d, 1, "ROLLBACK");
        assert!(gather(&d, 2, q).is_some(), "{s}, taken back");
    }
    // Its own additions, kept apart until COMMIT, are put in by the usual way.
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 2, "UPDATE item SET n = n + 1 WHERE id = 11");
    if let Some(g) = gather(&d, 2, q) {
        assert!(show(&g.finish().unwrap()).contains(&"11|1001|t10".to_string()));
    }
}

/// NOW() is one moment for the whole query: when it was gathered.
#[test]
fn the_time_is_when_it_was_gathered() {
    let mut d = filled(Db::in_memory());
    let g = gather(&d, 2, "SELECT NOW(6) FROM item WHERE id BETWEEN 1 AND 2").unwrap();
    let after = show(&ok(&mut d, 3, "SELECT NOW(6)"));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let got = show(&g.finish().unwrap());
    assert!(got[0] == got[1] && got[0] <= after[0], "{got:?}, and it was {after:?} once gathered");
}

fn paged(name: &str) -> (Db, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("beenga-gather-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    (Db::open_paged(Paging { every: 0, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0, dir)
}

/// Many ids looked up side by side in the page file: those that aren't there
/// give nothing, first and last of a block and of the table among them.
#[test]
fn ids_that_are_not_there() {
    let (d, dir) = paged("gone");
    let mut d = filled(d);
    ok(&mut d, 1, "DELETE FROM item WHERE id % 3 = 0 OR id < 5");
    ok(&mut d, 1, "CHECKPOINT");
    for from in [1, 2990, 11_985] {
        let ids: Vec<u64> = (from..from + 40).rev().collect();
        let q = format!("SELECT id, n FROM item WHERE id IN ({}) ORDER BY id", ids.iter().map(u64::to_string).collect::<Vec<_>>().join(", "));
        let want: Vec<String> = ids.iter().rev().filter(|i| **i % 3 != 0 && (5..=12_000).contains(*i)).map(|i| format!("{i}|{}", (i - 1) % 100)).collect();
        assert_eq!(show(&gather(&d, 2, &q).expect("gathered").finish().unwrap()), want, "from {from}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A bulk change kept as a rule is in what is looked up side by side.
#[test]
fn with_a_bulk_change_that_is_a_rule() {
    let (d, dir) = paged("rule");
    let mut d = filled(d);
    ok(&mut d, 1, "CREATE TABLE plain (n INT, m INT, KEY by_m (m))");
    let l: Vec<String> = (0..3000).map(|i| format!("({i}, {})", i % 50)).collect();
    ok(&mut d, 1, &format!("INSERT INTO plain (n, m) VALUES {}", l.join(",")));
    ok(&mut d, 1, "CHECKPOINT");
    ok(&mut d, 1, "UPDATE plain SET n = n + 10000");
    assert_eq!(d.bulk_rules(), 1);
    for (q, want) in [("SELECT id, n FROM plain WHERE id IN (7, 3, 2999)", ["3|10002", "7|10006", "2999|12998"]), ("SELECT id, n FROM plain WHERE m = 4 AND id < 120", ["5|10004", "55|10054", "105|10104"])] {
        assert_eq!(show(&gather(&d, 2, q).expect(q).finish().unwrap()), want, "{q}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A span of ids read beside small writes, from memory and from the page file:
/// all of it or, where that is too much, nothing.
#[test]
fn a_span_beside_small_writes_is_whole() {
    let (mut d, dir) = paged("span");
    ok(&mut d, 1, "CREATE TABLE plain (n INT NOT NULL)");
    let l: Vec<String> = (1..=1500).map(|i| format!("({i})")).collect();
    ok(&mut d, 1, &format!("INSERT INTO plain (n) VALUES {}", l.join(",")));
    for from in ["memory", "the page file"] {
        let mut whole = 0;
        for hi in [1u64, 16, 17, 999, 1000, 1001, 1002, 1400, 1500, 9000] {
            let s = shaped(&format!("SELECT COUNT(*), SUM(n) FROM plain WHERE id BETWEEN 1 AND {hi}")).unwrap();
            let n = hi.min(1500);
            let want = vec![format!("{n}|{}", n * (n + 1) / 2)];
            assert_eq!(show(&d.run_kept(1, s.stmt.clone(), false, Some(&s.fill)).unwrap()), want);
            if let Some(r) = d.small_read(2, &s.stmt, &s.fill) {
                assert_eq!(show(&r.finish(&s.fill).unwrap()), want, "1 to {hi} from {from}");
                whole += 1;
            }
        }
        assert!(whole >= 5, "only {whole} read beside, from {from}");
        ok(&mut d, 1, "CHECKPOINT");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// What is asked, how rows are found, and what is done with them, each with each.
#[test]
fn every_way_to_find_rows_with_every_thing_asked_of_them() {
    let mut d = filled(Db::in_memory());
    ok(&mut d, 1, "CREATE TABLE two (a INT, b INT, d DECIMAL(8,2), t VARCHAR(9) NOT NULL, KEY by_a (a), KEY by_ab (a, b), UNIQUE KEY by_t (t))");
    let l: Vec<String> = (0..300).map(|i| format!("({}, {}, {}.25, 'k{i}')", if i % 11 == 0 { "NULL".into() } else { (i % 9).to_string() }, i % 4, i)).collect();
    ok(&mut d, 1, &format!("INSERT INTO two (a, b, d, t) VALUES {}", l.join(",")));
    let asked = ["a, b", "id", "COUNT(*)", "COUNT(a)", "COUNT(b)", "COUNT(DISTINCT b)", "SUM(b)", "SUM(d)", "AVG(b)", "MIN(a)", "MAX(d)", "MIN(t), COUNT(*)", "GROUP_CONCAT(t ORDER BY t)", "SUM(a) + COUNT(*)", "COALESCE(SUM(d), 0)", "1"];
    let found = [
        "a = 3", "a = 99", "a IN (1, 2, 99)", "a BETWEEN 2 AND 4", "a > 6", "a <= 1", "a IS NULL", "a = 3 AND b = 1", "a = 3 AND b > 1", "a = 3 AND d > 50", "a IN (1, 2) AND b IN (0, 3)", "a = 3 OR a = 4",
        "t = 'k7'", "t IN ('k7', 'k8', 'no')", "t LIKE 'k1%'", "id BETWEEN 5 AND 40", "id IN (3, 9, 5000)", "id > 290", "id BETWEEN 5 AND 40 AND a = 3", "b = 2", "a = NULL",
    ];
    let then = ["", " GROUP BY b", " GROUP BY a HAVING COUNT(*) > 2", " ORDER BY id", " ORDER BY id DESC LIMIT 3", " LIMIT 2 OFFSET 1"];
    let (mut apart, mut refused) = (0, 0);
    for open in [false, true] {
        if open {
            // Rows another has changed and not committed: read as they were.
            ok(&mut d, 9, "BEGIN");
            ok(&mut d, 9, "UPDATE two SET a = 3, b = b + 1 WHERE id BETWEEN 20 AND 30");
            ok(&mut d, 9, "DELETE FROM two WHERE id = 4");
        }
        for (a, f, t) in (0..asked.len() * found.len() * then.len()).map(|n| (asked[n / found.len() / then.len()], found[n / then.len() % found.len()], then[n % then.len()])) {
            let q = format!("SELECT {a} FROM two WHERE {f}{t}");
            // No index is used for a column worked on, and so nothing is gathered.
            let plain = format!("SELECT {a} FROM two WHERE ({f}) AND RAND() >= 0{t}");
            let run = |d: &mut Db, q: &str| match shaped(q) {
                Some(s) => d.read_kept(2, &s.stmt, Some(&s.fill)),
                None => d.read_kept(2, &parse(q).unwrap()[0], None),
            };
            let sorted = |o: &Output| {
                let mut l = show(o);
                // Without an ORDER BY of the whole, the order is anyone's.
                if !t.contains("ORDER") { l.sort() }
                l
            };
            let loose = t.contains("LIMIT 2");
            let (want, here) = (run(&mut d, &plain), run(&mut d, &q));
            for _ in 0..2 {
                let Some(g) = gather(&d, 2, &q) else { continue };
                let got = g.finish();
                match (&got, want.as_ref().or(here.as_ref()).expect("one of them runs")) {
                    (Ok(x), Ok(y)) if loose => assert_eq!(x.rows().len(), y.rows().len(), "{q}"),
                    (Ok(x), Ok(y)) => assert_eq!(sorted(x), sorted(y), "{q}"),
                    (Err(_), Err(_)) => refused += 1,
                    (x, y) => panic!("{q}: {x:?} apart, {y:?} here"),
                }
                apart += 1;
            }
            if let (Some(Ok(x)), Some(Ok(y)), false) = (&here, &want, loose) {
                assert_eq!(sorted(x), sorted(y), "{q}, read here");
            }
        }
    }
    println!("{apart} finished apart, {refused} of them refused both ways");
    assert!(apart > 3000, "{apart}");
}
