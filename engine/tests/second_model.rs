//! Random work of many kinds against a model, and against the database had alone.
#![allow(dead_code)]

use beenga_engine::db::{Conn, Error, Paging};
use beenga_engine::log::Disk;
use beenga_engine::sql::{parse, shaped, Fill, Stmt};
use beenga_engine::turns::Turns;
use beenga_engine::types::Value;
use beenga_engine::{Db, Flush, Output};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

const THREADS: u64 = 8;
const LONG: Duration = Duration::from_millis(700);

fn once(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let (stmt, fill) = match shaped(sql) {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    };
    if let (Stmt::Select(_), Some(f)) = (&stmt, &fill) {
        // As the server asks while there are writes about.
        let got = db.beside().unwrap().small_read(conn, &stmt, f);
        return got.map_or_else(|| plainly(db, conn, &stmt, Some(f)), |g| g.finish(f));
    }
    // As the server asks: first as if it had nothing to wait for.
    let small = {
        let d = db.small().unwrap();
        d.small(conn, &stmt, fill.as_ref()).or_else(|| if Db::was_busy() { d.small_or_wait(conn, &stmt, fill.as_ref()) } else { None })
    };
    small.unwrap_or_else(|| db.alone().unwrap().run_kept(conn, stmt, false, fill.as_ref()))
}

/// A SELECT as the server reads it while there are no writes about.
fn plainly(db: &Turns<Db>, conn: Conn, stmt: &Stmt, fill: Option<&Fill>) -> Result<Output, Error> {
    {
        let d = db.read().unwrap();
        if let Some(g) = d.gather(conn, stmt, fill) {
            drop(d);
            return g.finish();
        }
        if let Some(r) = d.read_kept(conn, stmt, fill) {
            return r;
        }
    }
    db.alone().unwrap().run_kept(conn, stmt.clone(), false, fill)
}

/// Run it as the server does: again for as long as another has what it needs.
fn run(db: &Turns<Db>, conn: Conn, sql: &str) -> Result<Output, Error> {
    let from = Instant::now();
    loop {
        match once(db, conn, sql) {
            Err(Error::Blocked(on)) => {
                assert!(from.elapsed() < Duration::from_secs(20), "{conn} waits for ever for {on:?}: {sql}");
                std::thread::sleep(Duration::from_micros(50));
            }
            r => return r,
        }
    }
}

fn ok(db: &Turns<Db>, conn: Conn, sql: &str) -> Output {
    run(db, conn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn rows(db: &Turns<Db>, conn: Conn, sql: &str) -> Vec<Vec<String>> {
    match ok(db, conn, sql) {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(Value::to_string).collect()).collect(),
        o => panic!("{sql}: {o:?}"),
    }
}

fn number(db: &Turns<Db>, conn: Conn, sql: &str) -> i64 {
    rows(db, conn, sql)[0][0].parse().unwrap()
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

fn made(name: &str, sql: &[&str]) -> (Turns<Db>, PathBuf) {
    // Its own, whoever else gives the same name.
    static MADE: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!("beenga-together-{}-{}-{name}", std::process::id(), MADE.fetch_add(1, SeqCst)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("data");
    let db = Turns::new(Db::open(&path, Flush::Never).unwrap().0);
    for s in sql {
        ok(&db, 0, s);
    }
    (db, path)
}

/// How long `all` waits for enough to have happened. The check after it then
/// says what was too little.
const AT_MOST: Duration = Duration::from_secs(40);

/// `f` on every thread until the time is up and enough has happened, however
/// busy the machine is; what each gave. What is wrong is to be looked for before
/// what was too little: a fault can be why.
fn all<T: Send>(enough: impl Fn() -> bool, f: impl Fn(Conn, &mut Rng, &AtomicBool) -> T + Sync) -> Vec<T> {
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let hs: Vec<_> = (1..=THREADS)
            .map(|c| {
                let (f, stop) = (&f, &stop);
                s.spawn(move || f(c, &mut Rng(0x9e37_79b9_7f4a_7c15 ^ (c << 32)), stop))
            })
            .collect();
        let from = Instant::now();
        std::thread::sleep(LONG);
        // One that has failed won't get there.
        while !enough() && from.elapsed() < AT_MOST && !hs.iter().any(|h| h.is_finished()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, SeqCst);
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// Totals and indexes agree with the rows, nothing is still open, and the log
/// read again gives the same rows, in the same order.
fn sound(db: Turns<Db>, path: PathBuf, tables: &[&str]) {
    sound_as(db, path, tables, |path| Db::open(path, Flush::Never).unwrap().0);
}

fn sound_as(db: Turns<Db>, path: PathBuf, tables: &[&str], open: fn(&PathBuf) -> Db) {
    let see = |db: &Turns<Db>| -> Vec<Vec<Vec<String>>> { tables.iter().map(|t| rows(db, 0, &format!("SELECT * FROM {t} ORDER BY id"))).collect() };
    let check = |db: &Turns<Db>, when: &str| {
        let d = db.read().unwrap();
        d.check_kept().unwrap_or_else(|e| panic!("{when}: {e}"));
        d.check_indexes().unwrap_or_else(|e| panic!("{when}: {e}"));
    };
    check(&db, "as it is");
    let was = see(&db);
    drop(db);
    let again = Turns::new(open(&path));
    check(&again, "from the log");
    assert!(was == see(&again), "the log gives other rows");
    drop(again);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

/// No change is lost, by itself or in a transaction, whether it adds to the
/// row or needs what the row holds.

/// What came of a statement, as text: the kind of refusal, not its words.
fn told(r: &Result<Output, Error>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(Error::Key(n, _)) => format!("key {n}"),
        Err(e) => format!("{e:?}").split('(').next().unwrap().to_string(),
    }
}

/// The same statements, from four connections in turn, on two databases: one
/// runs what it can as small writes, the other never does. Every answer, what
/// each connection sees and what is stored must be the same all along.

fn paged(path: &PathBuf) -> Db {
    Db::open_paged(Paging { cache: 4096, every: 0, ..Paging::new(path.with_extension("pages")) }, |_| Ok(Box::new(Disk::open(path, Flush::Never)?))).unwrap().0
}

/// Eight connections, each with rows only it writes (it knows what they hold)
/// and counters all add to, over a page file with next to no cache, while
/// checkpoints are written. Small and ordinary statements are mixed.
#[test]
fn each_finds_what_it_committed() {
    for round in 0..2u64 {
        let (db, path) = made("model", &[
            "CREATE TABLE t (who INT NOT NULL, v INT NOT NULL, c VARCHAR(30) NOT NULL)", "CREATE INDEX by_v ON t (v)", "CREATE INDEX by_who ON t (who, c)",
            "CREATE TABLE o (n INT NOT NULL, big DECIMAL(12,2) NOT NULL DEFAULT 0)", "CREATE TABLE l IN o (v INT NOT NULL)", "CREATE INDEX l_v ON l (v)",
            "INSERT INTO o (n) VALUES (0),(0),(0),(0)",
        ]);
        drop(db);
        let db = Turns::new(paged(&path));
        let ended = AtomicU64::new(0);
        let saved = AtomicU64::new(0);
        let stop_saves = AtomicBool::new(false);
        let got = std::thread::scope(|s| {
            s.spawn(|| {
                while !stop_saves.load(SeqCst) {
                    let job = db.alone().unwrap().begin_checkpoint();
                    if let Ok(mut j) = job {
                        std::thread::sleep(Duration::from_millis(2));
                        j.write();
                        db.alone().unwrap().finish_checkpoint(&mut j).unwrap();
                        saved.fetch_add(1, SeqCst);
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
            });
            let got = all(|| ended.load(SeqCst) > 3000 && saved.load(SeqCst) > 5, |c, r, stop| {
                r.0 ^= round.wrapping_mul(0x1234_5678_9abc_def1);
                let mut mine: std::collections::BTreeMap<u64, (i64, String)> = Default::default();
                let mut lines: std::collections::BTreeMap<u64, (u64, i64)> = Default::default();
                let mut added = [0i64; 4];
                let mut mark = 0u64;
                'next: while !stop.load(SeqCst) {
                    let (mut m, mut l, mut a) = (mine.clone(), lines.clone(), added);
                    let open = r.below(3) != 0;
                    if open {
                        ok(&db, c, "BEGIN");
                    }
                    for _ in 0..if open { 1 + r.below(7) } else { 1 } {
                        mark += 1;
                        let pick = |r: &mut Rng, m: &std::collections::BTreeMap<u64, (i64, String)>| m.keys().nth(r.below(m.len().max(1) as u64) as usize).copied();
                        let kind = r.below(14);
                        let did: Result<(), Error> = (|| {
                            match kind {
                                0..=2 => {
                                    let v = r.below(50) as i64;
                                    let Output::Done { last_id: Some(id), .. } = run(&db, c, &format!("INSERT INTO t (who, v, c) VALUES ({c}, {v}, 'm{mark}')"))? else { panic!() };
                                    assert!(m.insert(id, (v, format!("m{mark}"))).is_none(), "id {id} given twice");
                                }
                                3 => {
                                    // An id of its own, now and then past all the others'.
                                    let next = db.read().unwrap().next_id("t").unwrap();
                                    let id = next + r.below(12);
                                    match run(&db, c, &format!("INSERT INTO t (id, who, v, c) VALUES ({id}, {c}, 1, 'o{mark}')")) {
                                        Ok(_) => assert!(m.insert(id, (1, format!("o{mark}"))).is_none(), "id {id} there twice"),
                                        Err(Error::Key(1062, _)) => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                                4 | 5 => if let Some(id) = pick(r, &m) {
                                    run(&db, c, &format!("UPDATE t SET v = v + 3 WHERE id = {id}"))?;
                                    m.get_mut(&id).unwrap().0 += 3;
                                },
                                6 => if let Some(id) = pick(r, &m) {
                                    run(&db, c, &format!("UPDATE t SET v = 7, c = 'u{mark}' WHERE id = {id}"))?;
                                    m.insert(id, (7, format!("u{mark}")));
                                },
                                7 => if let Some(id) = pick(r, &m) {
                                    assert_eq!(run(&db, c, &format!("DELETE FROM t WHERE id = {id}"))?, Output::Done { affected: 1, last_id: None, matched: 1 });
                                    m.remove(&id);
                                },
                                8 | 9 => {
                                    let i = r.below(4);
                                    run(&db, c, &format!("UPDATE o SET n = n + 1, big = big + 0.25 WHERE id = {}", i + 1))?;
                                    a[i as usize] += 1;
                                }
                                // Ordinary ones.
                                10 => {
                                    run(&db, c, &format!("INSERT INTO t (who, v, c) VALUES ({c}, 1, 'x{mark}'), ({c}, 2, 'y{mark}')"))?;
                                    for (v, x) in [(1, 'x'), (2, 'y')] {
                                        let q = format!("SELECT id FROM t WHERE who = {c} AND c = '{x}{mark}'");
                                        let Output::Rows { rows, .. } = run(&db, c, &q)? else { panic!() };
                                        let [r] = rows.as_slice() else { panic!("{q}: {rows:?}") };
                                        let Value::Int(id) = r[0] else { panic!() };
                                        assert!(m.insert(id as u64, (v, format!("{x}{mark}"))).is_none(), "id {id} given twice");
                                    }
                                }
                                11 => {
                                    let o = 1 + r.below(4);
                                    let Output::Done { last_id: Some(id), .. } = run(&db, c, &format!("INSERT INTO l (o_id, v) VALUES ({o}, {c})"))? else { panic!() };
                                    assert!(l.insert(id, (o, c as i64)).is_none());
                                }
                                12 => if let Some(id) = l.keys().nth(r.below(l.len().max(1) as u64) as usize).copied() {
                                    if r.below(2) == 0 {
                                        run(&db, c, &format!("UPDATE l SET v = v + 1000 WHERE id = {id}"))?;
                                        l.get_mut(&id).unwrap().1 += 1000;
                                    } else {
                                        run(&db, c, &format!("DELETE FROM l WHERE id = {id}"))?;
                                        l.remove(&id);
                                    }
                                },
                                _ => if let Some(id) = pick(r, &m) {
                                    let Output::Rows { rows, .. } = run(&db, c, &format!("SELECT v, c FROM t WHERE id = {id}"))? else { panic!() };
                                    assert_eq!(rows, [vec![Value::Int(m[&id].0), Value::Text(m[&id].1.clone())]], "row {id} of {c}");
                                },
                            }
                            Ok(())
                        })();
                        match did {
                            Ok(()) => {}
                            Err(Error::Deadlock) if open => continue 'next,
                            Err(e) => panic!("{kind}: {e:?}"),
                        }
                    }
                    if open && r.below(4) == 0 {
                        ok(&db, c, "ROLLBACK");
                    } else {
                        if open {
                            match run(&db, c, "COMMIT") {
                                Ok(_) => {}
                                Err(Error::Deadlock) => continue 'next,
                                Err(e) => panic!("{e:?}"),
                            }
                        }
                        (mine, lines, added) = (m, l, a);
                    }
                    ended.fetch_add(1, SeqCst);
                }
                (c, mine, lines, added)
            });
            stop_saves.store(true, SeqCst);
            got
        });
        eprintln!("round {round}: {} transactions, {} checkpoints, {} small", ended.load(SeqCst), saved.load(SeqCst), db.read().unwrap().small_made());
        let holds = |db: &Turns<Db>, when: &str| {
            let mut total = [0i64; 4];
            for (c, mine, lines, added) in &got {
                let want: Vec<Vec<String>> = mine.iter().map(|(id, (v, s))| vec![id.to_string(), v.to_string(), s.clone()]).collect();
                assert!(rows(db, 0, &format!("SELECT id, v, c FROM t WHERE who = {c} ORDER BY id")) == want, "{when}: rows of {c}");
                let all: Vec<Vec<String>> = lines.iter().map(|(id, (o, v))| vec![id.to_string(), o.to_string(), v.to_string()]).collect();
                assert!(rows(db, 0, &format!("SELECT id, o_id, v FROM l WHERE MOD(v, 1000) = {c} ORDER BY id")) == all, "{when}: lines of {c}");
                added.iter().zip(&mut total).for_each(|(a, t)| *t += a);
            }
            for (i, t) in total.iter().enumerate() {
                assert_eq!(number(db, 0, &format!("SELECT n FROM o WHERE id = {}", i + 1)), *t, "{when}: counter {i}");
                assert_eq!(number(db, 0, &format!("SELECT COUNT(*) FROM o WHERE id = {} AND big * 4 = n", i + 1)), 1);
            }
            assert_eq!(number(db, 0, "SELECT COUNT(*) FROM t"), got.iter().map(|g| g.1.len() as i64).sum::<i64>());
        };
        holds(&db, "as it is");
        let again = path.clone();
        sound_as(db, path, &["t", "o", "l"], paged);
        let _ = again;
    }
}

/// Statements of four connections, one after another, small on one database
/// and with the database alone on the other: owners, FOR UPDATE, changes of
/// many rows, rollbacks and bounds. Ids are given, so gaps don't differ.
#[test]
fn one_after_another_gives_what_alone_gives() {
    let mut small = 0;
    for seed in 1..=15u64 {
        let tables = [
            "CREATE TABLE o (n INT NOT NULL, few TINYINT NOT NULL DEFAULT 100)", "CREATE TABLE l IN o (v INT NOT NULL, d DECIMAL(6,2))", "CREATE INDEX l_v ON l (v)",
            "CREATE TABLE p (n INT NOT NULL CHECK (n >= 0), at INT)", "CREATE INDEX p_n ON p (n, at)",
            "INSERT INTO o (n) VALUES (1),(2),(3)", "INSERT INTO l (o_id, v, d) VALUES (1,1,1.5),(1,2,NULL),(2,3,3),(3,4,4),(3,5,5)", "INSERT INTO p (n, at) VALUES (5,1),(6,NULL),(7,3)",
        ];
        let ((a, pa), (b, pb)) = (made(&format!("sa{seed}"), &tables), made(&format!("sb{seed}"), &tables));
        let mut r = Rng(0xabcd_ef01_2345 ^ (seed << 33));
        for step in 0..600 {
            let (c, id, n) = (1 + r.below(4), 1 + r.below(6), r.below(9));
            let o = 1 + r.below(3);
            let sql = match r.below(34) {
                0..=2 => "BEGIN".into(),
                3..=5 => "COMMIT".into(),
                6 => "ROLLBACK".into(),
                7 | 8 => format!("UPDATE o SET n = n + {n} WHERE id = {o}"),
                9 => format!("UPDATE o SET few = few + {n} WHERE id = {o}"),
                10 => format!("UPDATE o SET few = few - {n} WHERE id = {o} AND few > 90"),
                11 | 12 => format!("UPDATE l SET v = v + 1 WHERE id = {id}"),
                13 => format!("UPDATE l SET v = {n}, d = 2 WHERE id = {id}"),
                14 | 15 => format!("DELETE FROM l WHERE id = {id}"),
                16 | 17 => format!("INSERT INTO l (id, o_id, v) VALUES ({id}, {o}, {n})"),
                18 | 19 => format!("UPDATE p SET n = n - {n} WHERE id = {id}"),
                20 => format!("UPDATE p SET n = {n} WHERE id = {id}"),
                21 | 22 => format!("DELETE FROM p WHERE id = {id}"),
                23 | 24 => format!("INSERT INTO p (id, n, at) VALUES ({id}, {n}, NULL)"),
                25 => format!("SELECT * FROM p WHERE id = {id}"),
                26 => format!("SELECT n, few FROM o WHERE id = {o}"),
                27 => format!("SELECT COUNT(*), SUM(v), SUM(d) FROM l WHERE o_id = {o}"),
                28 => "UPDATE l SET v = v + 1 WHERE v < 3".into(),
                29 => format!("SELECT SUM(n) FROM p WHERE id BETWEEN {} AND {id}", n),
                30 => "UPDATE p SET at = 4 WHERE n = 5".into(),
                31 => format!("FOR SELECT n FROM p WHERE id = {id}"),
                32 => format!("FOR SELECT COUNT(*) FROM l WHERE o_id = {o}"),
                _ => format!("UPDATE l SET o_id = {o} WHERE id = {id}"),
            };
            let was = a.read().unwrap().small_made();
            let alone = |d: &Turns<Db>, sql: &str| {
                let locking = sql.starts_with("FOR ");
                let sql = sql.trim_start_matches("FOR ");
                match shaped(sql) {
                    Some(s) if !locking && matches!(s.stmt, Stmt::Select(_)) => plainly(d, c, &s.stmt, Some(&s.fill)),
                    Some(s) => d.alone().unwrap().run_kept(c, s.stmt, locking, Some(&s.fill)),
                    None => d.alone().unwrap().run_as(c, parse(sql).unwrap().remove(0), locking),
                }
            };
            let one = if sql.starts_with("FOR ") { alone(&a, &sql) } else { once(&a, c, &sql) };
            let two = alone(&b, &sql);
            small += u64::from(a.read().unwrap().small_made() > was);
            // A row another only locked: refused at once alone, and after a wait beside others. Both will do.
            if told(&one) == "Blocked" && (told(&two) == "Refused" || told(&two).contains("affected: 0")) {
                a.alone().unwrap().stop_waiting(c);
                continue;
            }
            assert_eq!(told(&one), told(&two), "seed {seed}, step {step}, connection {c}: {sql}");
            for c in 1..=4 {
                for q in ["SELECT COUNT(*), SUM(n), SUM(at) FROM p", "SELECT o_id, COUNT(*), SUM(v) FROM l GROUP BY o_id ORDER BY o_id", "SELECT id FROM p WHERE n > 4 ORDER BY n, id", "SELECT id, o_id, v, d FROM l ORDER BY id"] {
                    assert_eq!(told(&alone(&a, q).map_err(|_| Error::Deadlock)), told(&alone(&b, q).map_err(|_| Error::Deadlock)), "seed {seed}, step {step} ({c} {sql}): {q}");
                }
            }
        }
        for c in 1..=4 {
            for d in [&a, &b] {
                let _ = d.alone().unwrap().run_as(c, Stmt::Rollback, false);
                d.alone().unwrap().stop_waiting(c);
            }
        }
        sound(a, pa, &["o", "l", "p"]);
        sound(b, pb, &["o", "l", "p"]);
    }
    eprintln!("{small} small");
    assert!(small > 1000);
}

/// A transaction that holds nothing yet can't be in a deadlock. B adds to a
/// row A has changed; A commits just as B is found to have to wait; A's next
/// transaction then wants what B holds.
#[test]
fn who_holds_nothing_is_in_no_deadlock() {
    let (db, path) = made("false", &["CREATE TABLE t (n INT NOT NULL, c INT NOT NULL)", "INSERT INTO t (n, c) VALUES (0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0),(0,0)"]);
    for s in ["UPDATE t SET n = n + 1 WHERE id = 1", "UPDATE t SET c = 1 WHERE id = 1"] {
        for _ in 0..2 { ok(&db, 0, s); }
    }
    let wrong = AtomicU64::new(0);
    let (met, until) = (AtomicU64::new(0), Instant::now() + Duration::from_secs(20));
    std::thread::scope(|s| {
        for p in 0..4u64 {
            let (db, wrong, met) = (&db, &wrong, &met);
            let (x, y) = (2 * p + 1, 2 * p + 2);
            s.spawn(move || {
                let c = 100 + p;
                while Instant::now() < until {
                    ok(db, c, "BEGIN");
                    // Nothing held so far.
                    if matches!(run(db, c, &format!("UPDATE t SET c = 5 WHERE id = {y}")), Err(Error::Deadlock)) {
                        wrong.fetch_add(1, SeqCst);
                        continue;
                    }
                    ok(db, c, "COMMIT");
                    ok(db, c, "BEGIN");
                    ok(db, c, &format!("UPDATE t SET c = 6 WHERE id = {x}"));
                    ok(db, c, "COMMIT");
                }
            });
            s.spawn(move || {
                let c = 200 + p;
                while Instant::now() < until {
                    ok(db, c, "BEGIN");
                    ok(db, c, &format!("UPDATE t SET c = 7 WHERE id = {y}"));
                    if matches!(once(db, c, &format!("UPDATE t SET n = n + 1 WHERE id = {x}")), Err(Error::Blocked(_))) {
                        met.fetch_add(1, SeqCst);
                        // Until it is woken and tries again.
                        std::thread::sleep(Duration::from_micros(100));
                        ok(db, c, &format!("UPDATE t SET n = n + 1 WHERE id = {x}"));
                    }
                    ok(db, c, "COMMIT");
                }
            });
        }
    });
    eprintln!("{} waits, {} transactions that held nothing were ended as deadlocks", met.load(SeqCst), wrong.load(SeqCst));
    sound(db, path, &["t"]);
    assert_eq!(wrong.load(SeqCst), 0);
}

/// The same, one step at a time. It shows the fault only where `small_update`
/// is made to stop for 200 ms between `small_add` and `small_wait`: as it is,
/// the moment is well under a microsecond.
#[test]
#[ignore = "needs a stop planted in small_update"]
fn a_note_of_waiting_made_late() {
    let (db, _path) = made("late", &["CREATE TABLE t (n INT NOT NULL, c INT NOT NULL)", "INSERT INTO t (n, c) VALUES (0,0),(0,0)"]);
    for s in ["UPDATE t SET n = n + 1 WHERE id = 1", "UPDATE t SET c = 1 WHERE id = 1"] {
        for _ in 0..2 { ok(&db, 0, s); }
    }
    for s in ["BEGIN", "UPDATE t SET c = 7 WHERE id = 2"] { ok(&db, 2, s); }
    for s in ["BEGIN", "UPDATE t SET c = 6 WHERE id = 1"] { ok(&db, 1, s); }
    std::thread::scope(|s| {
        let b = s.spawn(|| {
            let x = shaped("UPDATE t SET n = n + 1 WHERE id = 1").unwrap();
            let d = db.small().unwrap();
            d.small_or_wait(2, &x.stmt, Some(&x.fill)).map(|r| told(&r))
        });
        std::thread::sleep(Duration::from_millis(80));
        ok(&db, 1, "COMMIT");
        eprintln!("2 came back with {:?} after 1 had committed", b.join().unwrap());
    });
    ok(&db, 1, "BEGIN");
    let r = once(&db, 1, "UPDATE t SET c = 5 WHERE id = 2");
    assert!(matches!(r, Err(Error::Blocked(_))), "1 holds nothing, and no one waits for it: {r:?}");
}
