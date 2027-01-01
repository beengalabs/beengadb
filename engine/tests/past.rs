//! A plain read never waits for a row another transaction has
//! changed. It sees the row as it was committed. Each answer is compared with
//! that of a database given only what is committed and the reader's own changes.

use beenga_engine::sql::{parse, shaped};
use beenga_engine::db::{Gathered, Paging, Report};
use beenga_engine::{log::Disk, Flush};
use beenga_engine::{Db, Error, Output};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn run(d: &mut Db, c: u64, sql: &str) -> Result<Output, Error> {
    match shaped(sql) {
        Some(s) => d.run_kept(c, s.stmt, false, Some(&s.fill)),
        None => d.run_as(c, parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).remove(0), false),
    }
}
#[track_caller]
fn ok(d: &mut Db, c: u64, sql: &str) -> Output {
    run(d, c, sql).unwrap_or_else(|e| panic!("connection {c}: {sql}: {e}"))
}
fn show(o: &Output) -> Vec<String> {
    o.rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}
#[track_caller]
fn rows(d: &mut Db, c: u64, sql: &str) -> Vec<String> {
    show(&ok(d, c, sql))
}

const TABLES: [&str; 4] = [
    "CREATE TABLE person (k INT, s VARCHAR(9), KEY pk (k))",
    "CREATE TABLE note IN person (k INT, s VARCHAR(9), KEY nk (k))",
    "CREATE TABLE line IN note (k INT, s VARCHAR(9))",
    "CREATE TABLE lone (k INT, s VARCHAR(9), person_no BIGINT, KEY lk (k), KEY lp (person_no))",
];

fn fresh() -> Db {
    made(Db::in_memory())
}

fn made(mut d: Db) -> Db {
    TABLES.iter().for_each(|t| drop(ok(&mut d, 0, t)));
    d
}

/// A change to one row, by id, with every value given: run again in commit order it does the same.
fn change(r: &mut Rng) -> String {
    let (id, k, s) = (1 + r.below(14), r.below(12), ["a", "b", "c"][r.below(3) as usize]);
    let t = ["person", "note", "line", "lone"][r.below(4) as usize];
    let up = 1 + r.below(14);
    match (r.below(10), t) {
        (0..=3, "person") => format!("INSERT INTO person (id, k, s) VALUES ({id}, {k}, '{s}')"),
        (0..=3, "note") => format!("INSERT INTO note (id, person_id, k, s) VALUES ({id}, {up}, {k}, '{s}')"),
        (0..=3, "line") => format!("INSERT INTO line (id, note_id, k, s) VALUES ({id}, {up}, {k}, '{s}')"),
        (0..=3, _) => format!("INSERT INTO lone (id, k, s, person_no) VALUES ({id}, {k}, '{s}', {up})"),
        (4, _) => format!("DELETE FROM {t} WHERE id = {id}"),
        // To another owner, with all that is under it.
        (5, "note") => format!("UPDATE note SET person_id = {up} WHERE id = {id}"),
        (5, "line") => format!("UPDATE line SET note_id = {up} WHERE id = {id}"),
        (6, _) => format!("UPDATE {t} SET k = k + {} WHERE id = {id}", 1 + r.below(3)),
        _ => format!("UPDATE {t} SET k = {k}, s = '{s}' WHERE id = {id}"),
    }
}

fn question(r: &mut Rng) -> String {
    let (a, b, k) = (1 + r.below(14), 1 + r.below(14), r.below(12));
    let t = ["person", "note", "line", "lone"][r.below(4) as usize];
    let (lo, hi) = (a.min(b), a.max(b));
    let desc = ["", " DESC"][r.below(2) as usize];
    match r.below(28) {
        0 | 1 => format!("SELECT * FROM {t} WHERE id = {a}"),
        2 | 3 => format!("SELECT id, k FROM {t} WHERE id BETWEEN {lo} AND {hi}"),
        4 => format!("SELECT id, s FROM {t} WHERE k IN ({k}, {a}) ORDER BY id"),
        5 => format!("SELECT id, k FROM {t} WHERE k = {k} ORDER BY id"),
        6 => format!("SELECT id, k FROM {t} WHERE k > {k} AND s <> 'a' ORDER BY id"),
        7 => format!("SELECT s, COUNT(*), SUM(k) FROM {t} GROUP BY s ORDER BY s"),
        8 | 9 => format!("SELECT id, k FROM {t} ORDER BY id{desc} LIMIT {}", 1 + r.below(5)),
        10 => format!("SELECT id, k FROM {t} WHERE id >= {a} ORDER BY id{desc} LIMIT 3 OFFSET {}", r.below(3)),
        11 => format!("SELECT DISTINCT s FROM {t} WHERE id < {hi} ORDER BY s"),
        12 => format!("SELECT id, k FROM note WHERE person_id = {a} ORDER BY id"),
        13 => format!("SELECT id, note_id, k FROM line WHERE person_id = {a} ORDER BY id"),
        14 => format!("SELECT p.id, n.id, n.k FROM person p JOIN note n ON n.person_id = p.id WHERE p.k > {k} ORDER BY 1, 2"),
        15 => format!("SELECT p.id, l.id FROM person p LEFT JOIN lone l ON l.person_no = p.id WHERE p.id <= {hi} ORDER BY 1, 2"),
        16 => format!("SELECT l.id, p.s FROM lone l JOIN person p ON p.id = l.person_no WHERE l.k < {k} ORDER BY 1"),
        17 => "SELECT id FROM person p WHERE EXISTS (SELECT 1 FROM note n WHERE n.person_id = p.id AND n.k > p.k) ORDER BY id".into(),
        18 => format!("SELECT id, (SELECT COUNT(*) FROM lone l WHERE l.person_no = p.id) FROM person p WHERE id IN ({a}, {b}) ORDER BY id"),
        19 => format!("SELECT person_id, COUNT(*), SUM(k) FROM note GROUP BY person_id ORDER BY person_id LIMIT {a}"),
        20 => format!("SELECT COUNT(*), SUM(k) FROM note WHERE person_id = {a}"),
        21 => format!("SELECT s, k, s FROM {t} WHERE id BETWEEN {lo} AND {hi} ORDER BY k{desc}, id LIMIT {} OFFSET {}", 1 + r.below(4), r.below(3)),
        22 => format!("SELECT s, COUNT(*), SUM(k), MAX(id) FROM {t} WHERE id BETWEEN {lo} AND {hi} GROUP BY s HAVING COUNT(*) > 1 ORDER BY s"),
        23 => format!("SELECT CASE WHEN k < {k} THEN 'low' ELSE UPPER(s) END, k * 2 + 1 FROM {t} WHERE id IN ({a}, {b}, {k}) ORDER BY id"),
        24 => format!("SELECT DISTINCT s, k FROM {t} WHERE k BETWEEN {} AND {k} AND s LIKE '%b%' ORDER BY k, s", k / 2),
        25 => format!("SELECT SUM(k), AVG(k), GROUP_CONCAT(s ORDER BY id) FROM {t} WHERE id BETWEEN {lo} AND {hi}"),
        26 => format!("SELECT COUNT(DISTINCT s) FROM {t} WHERE k >= {k} AND id < {hi}"),
        _ => format!("SELECT MIN(k), MAX(k) FROM {t}"),
    }
}

/// One run: how many reads were compared, how many of those met what another had changed, and how many waited.
/// With a folder, the database is kept there, and saves itself every few changes.
fn a_run(seed: u64, steps: u32, dir: Option<&std::path::Path>) -> [u64; 7] {
    const CONNS: usize = 4;
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let open = || {
        let dir = dir.unwrap();
        let log = dir.join("db.log");
        Db::open_paged(Paging { cache: 1 << 20, every: 60, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
    };
    let mut d = if dir.is_some() { made(open()) } else { fresh() };
    // What is committed, in order, and each open transaction's own changes.
    let mut committed: Vec<String> = Vec::new();
    let mut own: Vec<Option<Vec<String>>> = vec![None; CONNS + 1];
    let (mut compared, mut met, mut waited) = (0, 0, 0);
    // Reads that have what they need and haven't finished, with their answers.
    let (mut late, mut finished) = (Vec::<(Gathered, Vec<String>, String)>::new(), 0);
    let (mut reports, mut reported, mut again, mut beside) = (Vec::<(Report, Vec<String>, String)>::new(), 0, 0, 0);
    let mut report_ends = |(p, want, q): (Report, Vec<String>, String)| match p.finish() {
        Some(o) => {
            assert_eq!(show(&o.unwrap_or_else(|e| panic!("seed {seed}: {q}: {e}"))), want, "seed {seed}, a report: {q}");
            reported += 1;
        }
        None => again += 1,
    };
    for _ in 0..steps {
        // Put together again a little at a time, whatever goes on.
        if r.below(3) == 0 {
            d.fold(r.below(6) as usize);
        }
        // Now and then there is none, and a checkpoint may begin.
        if r.below(60) == 0 {
            reports.drain(..).for_each(&mut report_ends);
        }
        beside += d.reporting() as u64;
        let c = 1 + r.below(CONNS as u64) as usize;
        match r.below(20) {
            0 if own[c].is_none() => {
                ok(&mut d, c as u64, "BEGIN");
                own[c] = Some(Vec::new());
            }
            1 if r.below(3) == 0 => {
                if let Some(mine) = own[c].take() {
                    // One that adds may have to wait for those that hold its rows: left open, then.
                    match run(&mut d, c as u64, "COMMIT") {
                        Ok(_) => committed.extend(mine),
                        Err(Error::Blocked(_)) => {
                            d.stop_waiting(c as u64);
                            own[c] = Some(mine);
                        }
                        Err(e) => panic!("COMMIT: {e}"),
                    }
                }
            }
            2 if r.below(4) == 0 => {
                if own[c].take().is_some() {
                    ok(&mut d, c as u64, "ROLLBACK");
                }
            }
            3..=9 => {
                let s = change(&mut r);
                match run(&mut d, c as u64, &s) {
                    // Its row wasn't there: run later, it might be.
                    Ok(Output::Done { matched: 0, .. }) => {}
                    Ok(_) => match &mut own[c] {
                        Some(l) => l.push(s),
                        None => committed.push(s),
                    },
                    Err(Error::Blocked(_)) => d.stop_waiting(c as u64),
                    Err(Error::Deadlock) => own[c] = None,
                    Err(_) => {}
                }
            }
            _ => {
                let q = question(&mut r);
                let mut e = fresh();
                for s in committed.iter().chain(own[c].iter().flatten()) {
                    ok(&mut e, 0, s);
                }
                let should = rows(&mut e, 0, &q);
                let gathered = match shaped(&q) {
                    Some(s) => d.gather(c as u64, &s.stmt, Some(&s.fill)),
                    None => d.gather(c as u64, &parse(&q).unwrap()[0], None),
                };
                if let Some(g) = gathered {
                    late.push((g, should.clone(), q.clone()));
                    if late.len() > 12 {
                        let (g, want, q) = late.swap_remove(r.below(12) as usize);
                        assert_eq!(show(&g.finish().unwrap()), want, "seed {seed}, finished late: {q}");
                        finished += 1;
                    }
                }
                let report = match shaped(&q) {
                    Some(s) => d.report(c as u64, &s.stmt, Some(&s.fill)),
                    None => d.report(c as u64, &parse(&q).unwrap()[0], None),
                };
                if let Some(p) = report {
                    reports.push((p, should.clone(), q.clone()));
                    if reports.len() > 5 {
                        report_ends(reports.swap_remove(r.below(5) as usize));
                    }
                }
                // Beside other reads first, as the server does; then by itself.
                let beside = shaped(&q).and_then(|s| d.read_kept(c as u64, &s.stmt, Some(&s.fill)));
                let got = match beside {
                    Some(r) => r,
                    None => run(&mut d, c as u64, &q),
                };
                match got {
                    Ok(o) => {
                        assert_eq!(show(&o), should, "seed {seed}, connection {c}: {q}\ncommitted {committed:#?}\nopen {own:#?}");
                        compared += 1;
                        // Everything as it is now: does what others have open change the answer?
                        for s in own.iter().enumerate().filter(|(i, _)| *i != c).flat_map(|(_, l)| l.iter().flatten()) {
                            let _ = run(&mut e, 0, s);
                        }
                        met += (rows(&mut e, 0, &q) != should) as u64;
                    }
                    Err(Error::Blocked(_)) => {
                        waited += 1;
                        d.stop_waiting(c as u64);
                    }
                    Err(Error::Deadlock) => own[c] = None,
                    Err(e) => panic!("seed {seed}: {q}: {e}"),
                }
            }
        }
    }
    for (g, want, q) in late {
        assert_eq!(show(&g.finish().unwrap()), want, "seed {seed}, finished last: {q}");
        finished += 1;
    }
    reports.into_iter().for_each(&mut report_ends);
    while d.fold(7) {}
    // All that was written is there, in every map, and after opening it again.
    for c in 1..=CONNS as u64 {
        if own[c as usize].is_some() {
            ok(&mut d, c, "ROLLBACK");
        }
    }
    let mut e = fresh();
    committed.iter().for_each(|s| drop(ok(&mut e, 0, s)));
    let mut same = |d: &mut Db| {
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
        for t in ["person", "note", "line", "lone"] {
            assert_eq!(rows(d, 0, &format!("SELECT * FROM {t} ORDER BY id")), rows(&mut e, 0, &format!("SELECT * FROM {t} ORDER BY id")), "seed {seed}: {t}");
        }
    };
    same(&mut d);
    let mut saves = 0;
    if dir.is_some() {
        ok(&mut d, 0, "CHECKPOINT");
        same(&mut d);
        assert!(d.page_note().is_none(), "{:?}", d.page_note());
        drop(d);
        let mut d = open();
        saves = 1;
        same(&mut d);
    }
    [compared, met, waited, finished, reported, again, beside * saves]
}

fn runs(first: u64, on_disk: bool) -> [u64; 7] {
    let all: Vec<[u64; 7]> = std::thread::scope(|s| {
        let one = |t: u64| {
            (0..12).map(|i| {
                let seed = first + t * 100 + i;
                let dir = std::env::temp_dir().join(format!("beenga-past-{}-{seed}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let got = a_run(seed, 500, on_disk.then_some(dir.as_path()));
                std::fs::remove_dir_all(&dir).unwrap();
                got
            }).collect::<Vec<_>>()
        };
        (0..4u64).map(|t| s.spawn(move || one(t))).collect::<Vec<_>>().into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    let n = all.iter().fold([0; 7], |a, b| std::array::from_fn(|i| a[i] + b[i]));
    println!("{} compared, {} where others' changes would have shown, {} waited, {} gathered and finished later, {} reports, {} to be run again", n[0], n[1], n[2], n[3], n[4], n[5]);
    n
}

#[test]
fn every_read_sees_what_is_committed_and_its_own() {
    let [compared, met, waited, late, reports, again, _] = runs(1, false);
    assert!(compared > 8000 && met > 1500, "{compared} {met} {waited}");
    assert!(waited < compared / 10, "{waited} of {compared} waited");
    assert!(late > 3000, "{late}");
    assert!(reports > 6000 && again < reports / 5, "{reports} {again}");
}

/// The same with pages on disk under it, saved again and again by itself.
#[test]
fn every_read_over_a_database_that_saves_itself() {
    let [compared, _, _, late, reports, again, _] = runs(5000, true);
    assert!(compared > 8000 && late > 3000 && reports > 4000 && again < reports / 5, "{compared} {late} {reports} {again}");
}

/// What a read can't take away, it still waits for.
#[test]
fn what_still_waits() {
    let waits = |d: &mut Db, q: &str| match run(d, 2, q) {
        Err(Error::Blocked(on)) => {
            assert_eq!(on, [1]);
            d.stop_waiting(2);
            true
        }
        Ok(_) => false,
        Err(e) => panic!("{q}: {e}"),
    };
    let start = || {
        let mut d = fresh();
        ok(&mut d, 0, "INSERT INTO person (k, s) VALUES (1, 'a'), (2, 'b'), (3, 'c')");
        ok(&mut d, 0, "INSERT INTO note (person_id, k) VALUES (1, 5), (1, 6), (2, 7)");
        ok(&mut d, 0, "CREATE TOP LIST best ON person BY SUM(note.k)");
        ok(&mut d, 1, "BEGIN");
        d
    };
    // One that locks what it reads, and a change.
    let mut d = start();
    ok(&mut d, 1, "UPDATE person SET k = 9 WHERE id = 1");
    assert_eq!(rows(&mut d, 2, "SELECT k FROM person WHERE id = 1"), ["1"]);
    assert!(matches!(d.run_as(2, parse("SELECT k FROM person WHERE id = 1").unwrap().remove(0), true), Err(Error::Blocked(_))));
    d.stop_waiting(2);
    assert!(waits(&mut d, "UPDATE person SET k = k + 1 WHERE id = 1"));
    assert!(waits(&mut d, "EXPLAIN ANALYZE SELECT k FROM person WHERE id = 1"));
    // A bulk rule: its rows aren't noted one by one.
    let mut d = start();
    let many: Vec<String> = (0..3000).map(|i| format!("({i}, 'm')")).collect();
    ok(&mut d, 2, &format!("INSERT INTO person (k, s) VALUES {}", many.join(",")));
    ok(&mut d, 1, "UPDATE person SET k = k + 1");
    assert!(waits(&mut d, "SELECT k FROM person WHERE id = 1"));
    // A table's definition.
    let mut d = start();
    ok(&mut d, 1, "CREATE INDEX ps ON person (s)");
    assert!(waits(&mut d, "SELECT k FROM person WHERE id = 1"));
    // Its own additions to a row: put in first, and the other's change to
    // another row is then taken away.
    let mut d = start();
    ok(&mut d, 1, "UPDATE person SET k = 9 WHERE id = 1");
    ok(&mut d, 2, "BEGIN");
    ok(&mut d, 2, "UPDATE person SET k = k + 1 WHERE id = 2");
    ok(&mut d, 2, "UPDATE person SET k = k + 1 WHERE id = 2");
    assert_eq!(rows(&mut d, 2, "SELECT id, k FROM person"), ["1|1", "2|4", "3|3"]);
}

/// With pages on disk under the changes, and rows the page file alone holds.
#[test]
fn over_pages_on_disk() {
    let dir = std::env::temp_dir().join(format!("beenga-past-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        let log = dir.join("db.log");
        Db::open_paged(Paging { cache: 1 << 20, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
    };
    let mut d = open();
    TABLES.iter().for_each(|t| drop(ok(&mut d, 0, t)));
    let l: Vec<String> = (1..=3000).map(|i| format!("({}, 'x', {})", i % 50, i % 7)).collect();
    ok(&mut d, 0, &format!("INSERT INTO lone (k, s, person_no) VALUES {}", l.join(",")));
    ok(&mut d, 0, "CHECKPOINT");
    drop(d);
    let mut d = open();
    let all = ["SELECT id, k FROM lone WHERE id BETWEEN 90 AND 120", "SELECT id FROM lone WHERE k = 3 ORDER BY id", "SELECT COUNT(*), SUM(k + 0) FROM lone WHERE s = 'x'", "SELECT id FROM lone ORDER BY id DESC LIMIT 4", "SELECT id FROM lone WHERE id < 103 ORDER BY id DESC LIMIT 4", "SELECT id FROM lone ORDER BY id LIMIT 5",
        // Many lots of ids before there are enough.
        "SELECT id FROM lone WHERE k + 0 = 3 ORDER BY id LIMIT 40", "SELECT id FROM lone WHERE k + 0 = 3 ORDER BY id DESC LIMIT 59", "SELECT id FROM lone WHERE k + 0 IN (0, 3, 1) ORDER BY id DESC LIMIT 178"];
    let was: Vec<Vec<String>> = all.iter().map(|q| rows(&mut d, 2, q)).collect();
    ok(&mut d, 1, "BEGIN");
    for s in ["UPDATE lone SET k = 3 WHERE id = 100", "DELETE FROM lone WHERE id = 103", "DELETE FROM lone WHERE id = 101", "DELETE FROM lone WHERE id = 1", "DELETE FROM lone WHERE id = 3000", "INSERT INTO lone (id, k, s) VALUES (4000, 3, 'x')", "UPDATE lone SET s = 'y', k = 40 WHERE id = 53"] {
        ok(&mut d, 1, s);
    }
    for (q, w) in all.iter().zip(&was) {
        assert_eq!(rows(&mut d, 2, q), *w, "{q}");
        assert_ne!(rows(&mut d, 1, q), *w, "{q}: its own changes show");
    }
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Runs no one has seen: `PAST_FROM=<seed> cargo test --release --test past -- --ignored`.
#[test]
#[ignore]
fn more_runs() {
    let from: u64 = std::env::var("PAST_FROM").map_or(1_000_000, |v| v.parse().unwrap());
    for i in 0..2 {
        runs(from + i * 1000, false);
        runs(from + 10_000 + i * 1000, true);
    }
}
