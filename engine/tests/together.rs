//! What must never happen when many connections write at once, asked of the
//! engine itself. Every statement
//! goes through `once`: how it is given the database is decided there alone.
//! Each test starts from rows already there, and ends with `sound`.

use beenga_engine::db::{Conn, Error, Paging};
use beenga_engine::log::{Disk, Medium, Mem};
use beenga_engine::sql::{parse, shaped, Fill, Stmt};
use beenga_engine::turns::Turns;
use beenga_engine::types::Value;
use beenga_engine::{Db, Flush, Output};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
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
#[test]
fn every_change_to_a_row_counts() {
    let (db, path) = made("counts", &["CREATE TABLE c (n INT NOT NULL, twice INT NOT NULL, tag INT NOT NULL)", "CREATE INDEX by_tag ON c (tag)", "INSERT INTO c (n, twice, tag) VALUES (0,0,0),(0,0,0),(0,0,0),(0,0,0),(0,0,0)"]);
    let made = AtomicU64::new(0);
    let done: i64 = all(|| made.load(SeqCst) > 100 && db.read().unwrap().small_made() > 100, |c, r, stop| {
        let mut done = 0;
        while !stop.load(SeqCst) {
            let (id, tag, how) = (1 + r.below(5), r.below(50), r.below(4));
            // `twice` is always two times `n`: seen otherwise, a change was made to an old row.
            let add = format!("UPDATE c SET n = n + 1, twice = twice + 2 WHERE id = {id}");
            let work = format!("UPDATE c SET n = n + 1, twice = twice + 2, tag = {tag} WHERE id = {id}");
            match how {
                0 => drop(ok(&db, c, &add)),
                1 => drop(ok(&db, c, &work)),
                _ => {
                    ok(&db, c, "BEGIN");
                    if matches!(run(&db, c, if how == 2 { &add } else { &work }), Err(Error::Deadlock)) {
                        continue;
                    }
                    // The same row again: the log must have the two in this order.
                    if how == 3 {
                        ok(&db, c, &format!("UPDATE c SET tag = {} WHERE id = {id}", 50 + tag));
                    }
                    if r.below(4) == 0 {
                        ok(&db, c, "ROLLBACK");
                        continue;
                    }
                    match run(&db, c, "COMMIT") {
                        Ok(_) => {}
                        Err(Error::Deadlock) => continue,
                        Err(e) => panic!("{e:?}"),
                    }
                }
            }
            done += 1;
            made.fetch_add(1, SeqCst);
        }
        done
    })
    .iter()
    .sum();
    let small = db.read().unwrap().small_made();
    eprintln!("{done} changes, {small} of them beside others");
    assert_eq!(number(&db, 0, "SELECT SUM(n) FROM c"), done);
    assert_eq!(number(&db, 0, "SELECT COUNT(*) FROM c WHERE twice <> n * 2"), 0);
    assert!(done > 100, "only {done} changes were made");
    assert!(small > 100, "only {small} ran beside others");
    sound(db, path, &["c"]);
}

/// Money moved between accounts: every read finds the same sum, from the rows
/// and from the kept total, and no transaction is half there.
#[test]
fn a_transaction_is_there_whole_or_not_at_all() {
    let (db, path) = made("whole", &["CREATE TABLE a (n INT NOT NULL, moved INT NOT NULL)"]);
    let values = vec!["(1000, 0)"; 20].join(",");
    ok(&db, 0, &format!("INSERT INTO a (n, moved) VALUES {values}"));
    let (reads, moves) = (AtomicU64::new(0), AtomicU64::new(0));
    all(|| reads.load(SeqCst) > 20 && moves.load(SeqCst) > 20, |c, r, stop| {
        while !stop.load(SeqCst) {
            if c <= 2 {
                assert_eq!(number(&db, c, "SELECT SUM(n) FROM a"), 20_000, "the kept total");
                let each: i64 = rows(&db, c, "SELECT n FROM a WHERE id > 0 ORDER BY id").iter().map(|x| x[0].parse::<i64>().unwrap()).sum();
                assert_eq!(each, 20_000, "the rows");
                reads.fetch_add(1, SeqCst);
                continue;
            }
            let (from, to, n) = (1 + r.below(20), 1 + r.below(20), 1 + r.below(9));
            if from == to {
                continue;
            }
            ok(&db, c, "BEGIN");
            let steps = [format!("UPDATE a SET n = n - {n}, moved = {c} WHERE id = {from}"), format!("UPDATE a SET n = n + {n}, moved = {c} WHERE id = {to}"), if r.below(3) == 0 { "ROLLBACK" } else { "COMMIT" }.to_string()];
            let mut held = true;
            for s in &steps {
                match run(&db, c, s) {
                    Ok(_) => {}
                    Err(Error::Deadlock) => {
                        held = false;
                        break;
                    }
                    Err(e) => panic!("{s}: {e:?}"),
                }
            }
            moves.fetch_add(u64::from(held), SeqCst);
        }
    });
    let (reads, moves) = (reads.into_inner(), moves.into_inner());
    assert_eq!(number(&db, 0, "SELECT SUM(n) FROM a"), 20_000);
    assert!(reads > 20 && moves > 20, "{reads} reads, {moves} moves");
    sound(db, path, &["a"]);
}

/// Of many who give one unique value, one has it. No id is given twice.
#[test]
fn a_unique_value_and_an_id_are_given_once() {
    let (db, path) = made("unique", &["CREATE TABLE u (v INT NOT NULL, who INT NOT NULL)", "CREATE UNIQUE INDEX one ON u (v)", "INSERT INTO u (v, who) VALUES (0, 0)"]);
    let next = AtomicU64::new(1);
    let (went, back) = (AtomicU64::new(0), AtomicU64::new(0));
    let got = all(|| went.load(SeqCst) > 50 && back.load(SeqCst) > 50, |c, r, stop| {
        let (mut mine, mut refused) = (Vec::new(), 0);
        while !stop.load(SeqCst) {
            // Several try each value at about the same time.
            let v = next.load(SeqCst) + r.below(2);
            let open = r.below(3) == 0;
            if open {
                ok(&db, c, "BEGIN");
            }
            let made = run(&db, c, &format!("INSERT INTO u (v, who) VALUES ({v}, {c})"));
            next.fetch_max(v + 1 - r.below(2), SeqCst);
            match made {
                Ok(Output::Done { last_id: Some(id), .. }) => {
                    if open && r.below(3) == 0 {
                        ok(&db, c, "ROLLBACK");
                        continue;
                    }
                    if open {
                        ok(&db, c, "COMMIT");
                    }
                    mine.push((id.to_string(), v.to_string(), c.to_string()));
                    went.fetch_add(1, SeqCst);
                }
                Err(Error::Key(1062, _)) => {
                    refused += 1;
                    back.fetch_add(1, SeqCst);
                    if open {
                        ok(&db, c, "ROLLBACK");
                    }
                }
                Err(Error::Deadlock) => {}
                o => panic!("{o:?}"),
            }
        }
        (mine, refused)
    });
    let refused: u64 = got.iter().map(|g| g.1).sum();
    let mut want: Vec<_> = got.into_iter().flat_map(|g| g.0).collect();
    let mut have: Vec<_> = rows(&db, 0, "SELECT id, v, who FROM u WHERE id > 1").into_iter().map(|r| (r[0].clone(), r[1].clone(), r[2].clone())).collect();
    want.sort();
    have.sort();
    assert!(want == have, "{} were told they went in, {} are there", want.len(), have.len());
    let mut values: Vec<_> = have.iter().map(|h| &h.1).collect();
    values.sort();
    values.dedup();
    assert_eq!(values.len(), have.len(), "a unique value is there twice");
    assert!(want.len() > 50 && refused > 50, "{} went in, {refused} were refused", want.len());
    sound(db, path, &["u"]);
}

/// Rows are added under owners, and to rows named by a foreign key, while
/// those are deleted: none is left whose owner is gone.
#[test]
fn no_row_is_left_without_its_owner() {
    let (db, path) = made("owner", &["CREATE TABLE o (n INT NOT NULL)", "CREATE TABLE l IN o (n INT NOT NULL)", "CREATE TABLE f (o_to INT NOT NULL, FOREIGN KEY (o_to) REFERENCES o (id))", "CREATE TABLE g (o_to INT, FOREIGN KEY (o_to) REFERENCES o (id))", "INSERT INTO o (n) VALUES (0),(0),(0),(0)", "INSERT INTO l (o_id, n) VALUES (1, 1)", "INSERT INTO f (o_to) VALUES (2)", "INSERT INTO g (o_to) VALUES (3), (NULL)"]);
    let (put, gone) = (AtomicU64::new(0), AtomicU64::new(0));
    // Asked for an owner that was gone: as a row's owner, and by each kind of
    // foreign key. One that may be NULL is looked up in another place than one that may not.
    let none = [const { AtomicU64::new(0) }; 3];
    all(|| put.load(SeqCst) > 50 && gone.load(SeqCst) > 5 && none.iter().all(|n| n.load(SeqCst) > 5), |c, r, stop| {
        while !stop.load(SeqCst) {
            // Among the last few owners, so that they are often the same ones.
            let last = number(&db, c, "SELECT MAX(id) FROM o") as u64;
            let id = last.saturating_sub(r.below(3)).max(1);
            let open = r.below(3) == 0;
            if open {
                ok(&db, c, "BEGIN");
            }
            let what = r.below(6);
            let sql = match what {
                0 => "INSERT INTO o (n) VALUES (0)".to_string(),
                1 | 2 => format!("INSERT INTO l (o_id, n) VALUES ({id}, 1)"),
                3 => format!("INSERT INTO f (o_to) VALUES ({id})"),
                4 => format!("INSERT INTO g (o_to) VALUES ({id})"),
                _ => format!("DELETE FROM o WHERE id = {id}"),
            };
            match run(&db, c, &sql) {
                Ok(Output::Done { affected, .. }) => {
                    if what == 5 { &gone } else { &put }.fetch_add(affected, SeqCst);
                }
                Err(Error::Key(1452, _)) => drop(none[match what {
                    3 => 1,
                    4 => 2,
                    _ => 0,
                }].fetch_add(1, SeqCst)),
                // The owner is gone, or has rows.
                Err(Error::Refused(_) | Error::Key(..)) => {}
                Err(Error::Deadlock) => continue,
                o => panic!("{sql}: {o:?}"),
            }
            if open {
                ok(&db, c, if r.below(3) == 0 { "ROLLBACK" } else { "COMMIT" });
            }
        }
    });
    let (put, gone) = (put.into_inner(), gone.into_inner());
    let none = none.map(AtomicU64::into_inner);
    eprintln!("{put} put in, {gone} deleted, owners that were gone: {none:?}");
    let there: std::collections::HashSet<String> = rows(&db, 0, "SELECT id FROM o").into_iter().map(|r| r[0].clone()).collect();
    for q in ["SELECT o_id FROM l", "SELECT o_to FROM f", "SELECT o_to FROM g WHERE o_to IS NOT NULL"] {
        let lost: Vec<_> = rows(&db, 0, q).into_iter().filter(|r| !there.contains(&r[0])).collect();
        assert!(lost.is_empty(), "{q}: owners that are gone: {lost:?}");
    }
    assert!(put > 50 && gone > 5, "{put} put in, {gone} deleted");
    assert!(none.iter().all(|n| *n > 5), "too few asked for an owner that was gone: {none:?}");
    sound(db, path, &["o", "l", "f", "g"]);
}

/// Transactions that take two rows in opposite orders: someone is told of the
/// deadlock, everyone else goes on, and what was rolled back is not there.
#[test]
fn a_deadlock_ends_and_leaves_nothing() {
    let (db, path) = made("deadlock", &["CREATE TABLE d (n INT NOT NULL, who INT NOT NULL)", "INSERT INTO d (n, who) VALUES (0,0),(0,0),(0,0)"]);
    let (ended, met) = (AtomicU64::new(0), AtomicU64::new(0));
    let got = all(|| ended.load(SeqCst) > 20 && met.load(SeqCst) > 0, |c, r, stop| {
        let (mut done, mut dead) = (0, 0);
        'next: while !stop.load(SeqCst) {
            let (a, b) = (1 + r.below(3), 1 + r.below(3));
            ok(&db, c, "BEGIN");
            for s in [format!("UPDATE d SET n = n + 1, who = {c} WHERE id = {a}"), format!("UPDATE d SET n = n + 1, who = {c} WHERE id = {b}"), "COMMIT".into()] {
                match run(&db, c, &s) {
                    Ok(_) => std::thread::yield_now(),
                    Err(Error::Deadlock) => {
                        dead += 1;
                        met.fetch_add(1, SeqCst);
                        continue 'next;
                    }
                    Err(e) => panic!("{s}: {e:?}"),
                }
            }
            done += 1;
            ended.fetch_add(1, SeqCst);
        }
        (done, dead)
    });
    let (done, dead) = got.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    assert_eq!(number(&db, 0, "SELECT SUM(n) FROM d"), done * 2);
    assert!(done > 20 && dead > 0, "{done} committed, {dead} deadlocks");
    sound(db, path, &["d"]);
}

/// The log has the changes to a row in the order they were made. All threads
/// go through the rows together, so who is last at each is a close thing; the
/// log read again must say the same one was.
#[test]
fn the_last_change_to_a_row_is_the_last_in_the_log() {
    let (db, path) = made("last", &["CREATE TABLE t (n INT NOT NULL)"]);
    let count = 400;
    ok(&db, 0, &format!("INSERT INTO t (n) VALUES {}", vec!["(0)"; count].join(",")));
    for _ in 0..3 {
        ok(&db, 0, "UPDATE t SET n = 1 WHERE id = 1");
    }
    let (was, start) = (db.read().unwrap().small_made(), std::sync::Barrier::new(THREADS as usize));
    std::thread::scope(|s| {
        for c in 1..=THREADS {
            let (db, start) = (&db, &start);
            s.spawn(move || {
                for round in 0..5 {
                    for id in 1..=count {
                        if id % 20 == 1 {
                            start.wait();
                        }
                        ok(db, c, &format!("UPDATE t SET n = {} WHERE id = {id}", 10 + c * 10 + round));
                    }
                }
            });
        }
    });
    let (small, all) = (db.read().unwrap().small_made() - was, THREADS * 5 * count as u64);
    assert_eq!(small, all, "all of them ran beside others");
    sound(db, path, &["t"]);
}

/// A small write leaves alone what it doesn't know how to keep: each of these
/// must come out as when the database is had alone, and be refused the same.
#[test]
fn a_small_write_does_what_one_alone_would() {
    let (db, path) = made(
        "same",
        &[
            "CREATE TABLE p (n INT NOT NULL)",
            "CREATE TABLE q IN p (v INT NOT NULL, u INT, to_p INT, FOREIGN KEY (to_p) REFERENCES p (id))",
            "CREATE TABLE w (u INT NOT NULL, n INT NOT NULL CHECK (n < 100))",
            "CREATE UNIQUE INDEX one_u ON w (u)",
            "CREATE INDEX q_v ON q (v)",
            "INSERT INTO p (n) VALUES (1),(2),(3)",
            "INSERT INTO q (p_id, v, u, to_p) VALUES (1,10,1,NULL),(1,20,2,2),(2,30,3,3)",
            "INSERT INTO w (u, n) VALUES (1,1),(2,2),(3,3)",
        ],
    );
    let small = || db.read().unwrap().small_made();
    // Twice first, so that the plan is kept and it can run as a small write.
    for (sql, beside) in [("UPDATE q SET v = 11 WHERE id = 1", true), ("UPDATE q SET v = v + 5 WHERE id = 2", true), ("UPDATE w SET n = 7 WHERE id = 1", false), ("UPDATE w SET u = 9 WHERE id = 1", false), ("UPDATE q SET to_p = 1 WHERE id = 2", false)] {
        ok(&db, 1, sql);
        ok(&db, 1, sql);
        let was = small();
        ok(&db, 1, &sql.replace("11", "12").replace("= 7", "= 8").replace("u = 9", "u = 10").replace("to_p = 1", "to_p = 2"));
        assert_eq!(small() > was, beside, "{sql}");
    }
    let refused = |sql: &str| match run(&db, 1, sql) {
        Err(Error::Key(n, _)) => n,
        Err(Error::Refused(_)) => 1,
        o => panic!("{sql}: {o:?}"),
    };
    assert_eq!(refused("UPDATE w SET u = 2 WHERE id = 1"), 1062);
    assert_eq!(refused("UPDATE w SET n = 200 WHERE id = 1"), 1);
    assert_eq!(refused("UPDATE q SET to_p = 99 WHERE id = 2"), 1452);
    // A value too large for its column is refused, and changes nothing.
    assert_eq!(refused("UPDATE q SET v = 99999999999 WHERE id = 1"), 1);
    assert_eq!(rows(&db, 1, "SELECT v FROM q WHERE id = 1"), [["12"]]);
    // A row that isn't there.
    assert!(matches!(ok(&db, 1, "UPDATE q SET v = 11 WHERE id = 77"), Output::Done { affected: 0, matched: 0, .. }));
    // In a transaction it is that transaction's, and is taken back with it.
    ok(&db, 1, "BEGIN");
    ok(&db, 1, "UPDATE q SET v = 500 WHERE id = 1");
    assert!(matches!(once(&db, 2, "UPDATE q SET v = 600 WHERE id = 1"), Err(Error::Blocked(_))));
    ok(&db, 1, "ROLLBACK");
    assert_eq!(rows(&db, 1, "SELECT v FROM q WHERE id = 1"), [["12"]]);
    assert_eq!(rows(&db, 1, "SELECT id FROM q WHERE v = 12"), [["1"]]);
    assert_eq!(rows(&db, 1, "SELECT SUM(v) FROM q WHERE p_id = 1"), [["47"]]);
    sound(db, path, &["p", "q", "w"]);
}

/// Where more than the row and its indexes has to be kept, or may be refused,
/// it isn't a small write: each case with one that is, just before.
#[test]
fn what_needs_more_than_the_row_is_not_a_small_write() {
    let cases: [(&str, &[&str]); 3] = [
        ("a top list", &["CREATE TOP LIST best ON p BY SUM(q.v)"]),
        ("a CHECK on totals", &["CREATE TABLE q2 IN p (v INT NOT NULL, CHECK (SUM(v) <= 100))", "INSERT INTO q2 (p_id, v) VALUES (1,10),(1,20)", "DROP TABLE q", "ALTER TABLE q2 RENAME TO q"]),
        ("a bulk rule", &["UPDATE q SET v = v + 1 WHERE p_id = 1"]),
    ];
    for (name, make) in cases {
        let (db, path) = made("more", &["CREATE TABLE p (n INT NOT NULL)", "CREATE TABLE q IN p (v INT NOT NULL)", "CREATE INDEX q_v ON q (v)", "INSERT INTO p (n) VALUES (1),(2)"]);
        let many = vec!["(1, 1)"; 400].join(",");
        ok(&db, 0, &format!("INSERT INTO q (p_id, v) VALUES {many}"));
        let set = |v: u32| run(&db, 1, &format!("UPDATE q SET v = {v} WHERE id = 1"));
        let small = || db.read().unwrap().small_made();
        for v in 2..5 {
            set(v).unwrap();
        }
        assert!(small() > 0, "{name}: none is small before it");
        make.iter().for_each(|m| drop(ok(&db, 1, m)));
        for v in 5..8 {
            let was = small();
            set(v).unwrap();
            assert_eq!(small(), was, "{name}");
        }
        if name == "a CHECK on totals" {
            assert!(set(200).is_err(), "{name}: past it");
            assert_eq!(rows(&db, 1, "SELECT SUM(v) FROM q"), [["27"]]);
        }
        if name == "a top list" {
            set(1000).unwrap();
            assert_eq!(rows(&db, 1, "SELECT p.id, SUM(q.v) FROM p JOIN q ON q.p_id = p.id GROUP BY p.id ORDER BY SUM(q.v) DESC LIMIT 1"), [["1", "1399"]]);
        }
        sound(db, path, &["p", "q"]);
    }
}

/// With a size limit small writes still run beside others. One that would go
/// past it is refused, one that shrinks a row isn't, and with room made again
/// they go on as they did.
#[test]
fn a_size_limit_holds_for_small_writes() {
    let (db, path) = made("size", &["CREATE TABLE t (s TEXT)", "INSERT INTO t (s) VALUES ('a'), ('b')"]);
    db.alone().unwrap().set_size_limit(Some(2_000));
    let bytes = || {
        let d = db.read().unwrap();
        assert_eq!(d.data_bytes().unwrap(), d.count_bytes(), "the count isn't what is there");
        d.data_bytes().unwrap()
    };
    // Twice first, so that the plans are kept.
    for _ in 0..2 {
        ok(&db, 1, "UPDATE t SET s = 'c' WHERE id = 1");
        ok(&db, 1, "DELETE FROM t WHERE id = 99");
    }
    let (x900, x1500, x5000) = ("x".repeat(900), "x".repeat(1_500), "x".repeat(5_000));
    let was = bytes();
    beside(&db, 1, &format!("UPDATE t SET s = '{x900}' WHERE id = 1"));
    assert_eq!(bytes(), was + 899);
    beside(&db, 1, &format!("INSERT INTO t (s) VALUES ('{x900}')"));
    let full = bytes();
    for q in [format!("UPDATE t SET s = '{x5000}' WHERE id = 1"), format!("UPDATE t SET s = '{x1500}' WHERE id = 1"), format!("INSERT INTO t (s) VALUES ('{x900}')")] {
        let s = shaped(&q).unwrap();
        assert!(db.small().unwrap().small(1, &s.stmt, Some(&s.fill)).is_none(), "the other way says why");
        assert!(Db::was_busy(), "it may run beside others another time");
        for begin in [false, true] {
            if begin {
                ok(&db, 1, "BEGIN");
            }
            assert!(matches!(run(&db, 1, &q), Err(Error::Full(_))), "{q}");
            if begin {
                ok(&db, 1, "ROLLBACK");
            }
            assert_eq!(bytes(), full, "{q}");
        }
    }
    beside(&db, 1, "UPDATE t SET s = 'small' WHERE id = 1");
    beside(&db, 1, "DELETE FROM t WHERE id = 3");
    assert_eq!(bytes(), was + 4);
    beside(&db, 1, &format!("INSERT INTO t (s) VALUES ('{x1500}')"));
    // In a transaction, and taken back with it.
    let was = bytes();
    for s in ["BEGIN", "UPDATE t SET s = 'much longer than it was' WHERE id = 1", "DELETE FROM t WHERE id = 2", "INSERT INTO t (s) VALUES ('new')"] {
        beside(&db, 1, s);
        bytes();
    }
    assert_ne!(bytes(), was);
    ok(&db, 1, "ROLLBACK");
    assert_eq!(bytes(), was);
    // Already past a lower limit: what shrinks a row goes on, what grows one doesn't.
    db.alone().unwrap().set_size_limit(Some(100));
    beside(&db, 1, "UPDATE t SET s = 'tiny' WHERE id = 1");
    assert!(matches!(run(&db, 1, "UPDATE t SET s = 'longer' WHERE id = 1"), Err(Error::Full(_))));
    // No limit any more: still counted, and nothing refused.
    db.alone().unwrap().set_size_limit(None);
    beside(&db, 1, &format!("UPDATE t SET s = '{x5000}' WHERE id = 1"));
    bytes();
    sound(db, path, &["t"]);
}

/// What is left of a limit can be used to the last byte, and no further: so
/// nothing is still held for a transaction that ended. `t` has a text `s`,
/// and what `more` says beside it, of `other` bytes with the row's key.
fn full_to_the_last_byte(db: &Turns<Db>, limit: u64, cols: &str, more: &str, other: u64) {
    let left = limit - db.read().unwrap().data_bytes().unwrap();
    assert!(left > other + 4, "no room to try it: {left}");
    let of = |n: u64| format!("INSERT INTO t ({cols}) VALUES ({more}'{}')", "z".repeat(n as usize));
    assert!(matches!(run(db, 9, &of(left - other - 4 + 1)), Err(Error::Full(_))), "one byte too many");
    ok(db, 9, &of(left - other - 4));
    assert_eq!(db.read().unwrap().data_bytes(), Some(limit));
}

/// What an open transaction took out may come back: until it commits, there
/// is no room there for others. For itself there is.
#[test]
fn what_a_rollback_brings_back_was_no_ones_to_use() {
    let a = |n: usize| "a".repeat(n);
    for beside_others in [true, false] {
        let (db, path) = made("back", &["CREATE TABLE t (s TEXT)", &format!("INSERT INTO t (s) VALUES ('{0}'), ('{0}'), ('{0}'), ('{0}')", a(200))]);
        for _ in 0..2 {
            ok(&db, 1, "DELETE FROM t WHERE id = 99");
            ok(&db, 1, "UPDATE t SET s = 'x' WHERE id = 98");
        }
        db.alone().unwrap().set_size_limit(Some(1_000));
        let run = |c: Conn, q: &str| match beside_others {
            true => once(&db, c, q),
            false => db.alone().unwrap().run_kept(c, parse(q).unwrap().remove(0), false, None),
        };
        let put = |c: Conn, n: usize| run(c, &format!("INSERT INTO t (s) VALUES ('{}')", a(n)));
        let full = |r: Result<Output, Error>| matches!(r, Err(Error::Full(_)));
        let now = || db.read().unwrap().data_bytes().unwrap();
        let start = now();
        for end in ["ROLLBACK", "COMMIT"] {
            run(1, "BEGIN").unwrap();
            for q in ["DELETE FROM t WHERE id = 1", "DELETE FROM t WHERE id = 2", "UPDATE t SET s = 'short' WHERE id = 3"] {
                run(1, q).unwrap();
            }
            assert!(now() < 400);
            assert!(full(put(2, 200)), "{end}: another took what may come back");
            put(2, 20).unwrap();
            // Its own to use, as much as it took out and what was left.
            put(1, 400).unwrap();
            assert!(full(put(1, 400)), "{end}: it took more than there was");
            assert!(full(put(2, 200)), "{end}: another took what may come back, part of it used again");
            run(1, end).unwrap();
            assert!(now() <= 1_000, "{end}: {}", now());
            if end == "ROLLBACK" {
                assert_eq!(now(), start + 20 + 4 + 12);
                assert!(full(put(2, 200)));
            } else {
                put(2, 100).unwrap();
            }
        }
        full_to_the_last_byte(&db, 1_000, "s", "", 12);
        assert_eq!(db.read().unwrap().count_bytes(), 1_000);
        sound(db, path, &["t"]);
    }
}

/// What a COMMIT itself puts in the rows is counted too: an addition that
/// fills an empty time of the last change makes its row larger.
#[test]
fn what_a_commit_adds_is_counted() {
    let (db, path) = made("adds-size", &["CREATE TABLE t (n INT NOT NULL, at DATETIME NULL ON UPDATE CURRENT_TIMESTAMP)", "INSERT INTO t (n) VALUES (1), (2), (3), (4)"]);
    db.alone().unwrap().set_size_limit(Some(10_000));
    // On a row that isn't there, so that the plan is kept and none is filled.
    for _ in 0..3 {
        ok(&db, 1, "UPDATE t SET n = n + 1 WHERE id = 99");
    }
    let sizes = || (db.read().unwrap().data_bytes().unwrap(), db.read().unwrap().count_bytes());
    let (was, _) = sizes();
    for (id, small) in [(1, true), (2, false)] {
        beside(&db, 1, "BEGIN");
        beside(&db, 1, &format!("UPDATE t SET n = n + 1 WHERE id = {id}"));
        assert_eq!(sizes(), (was + 7 * (id - 1), was + 7 * (id - 1)), "it is only owed until the COMMIT");
        if small {
            beside(&db, 1, "COMMIT");
        } else {
            db.alone().unwrap().run_as(1, Stmt::Commit, false).unwrap();
        }
        assert_eq!(sizes(), (was + 7 * id, was + 7 * id), "row {id}");
    }
    sound(db, path, &["t"]);
}

/// Many at once at the edge of the limit: it is never passed, not for a
/// moment, and in the end what is counted is what is there.
#[test]
fn many_at_once_never_pass_the_size_limit() {
    const LIMIT: u64 = 5_000;
    let (db, path) = made("edge", &["CREATE TABLE t (n INT NOT NULL, s TEXT NOT NULL)", "INSERT INTO t (n, s) VALUES (0,'a'),(0,'a'),(0,'a'),(0,'a'),(0,'a'),(0,'a'),(0,'a'),(0,'a')"]);
    db.alone().unwrap().set_size_limit(Some(LIMIT));
    let (full, fine, small) = (AtomicU64::new(0), AtomicU64::new(0), || db.read().unwrap().small_made());
    let was = small();
    all(
        || full.load(SeqCst) > 300 && fine.load(SeqCst) > 1_000,
        |c, r, stop| {
            while !stop.load(SeqCst) {
                let tx = r.below(3) == 0;
                if tx {
                    ok(&db, c, "BEGIN");
                }
                for _ in 0..1 + r.below(3) {
                    let (id, long) = (1 + r.below(8), "y".repeat(r.below(400) as usize));
                    let got = once(&db, c, &match r.below(5) {
                        0 => format!("DELETE FROM t WHERE id = {}", 9 + r.below(60)),
                        1 => format!("INSERT INTO t (id, n, s) VALUES ({}, 1, '{long}')", 9 + r.below(60)),
                        2 => format!("UPDATE t SET n = n + 1 WHERE id = {id}"),
                        _ => format!("UPDATE t SET s = '{long}' WHERE id = {id}"),
                    });
                    match got {
                        Ok(_) => fine.fetch_add(1, SeqCst),
                        Err(Error::Full(_)) => full.fetch_add(1, SeqCst),
                        Err(Error::Blocked(_) | Error::Deadlock | Error::Key(1062, _)) => 0,
                        Err(e) => panic!("{e:?}"),
                    };
                    let now = db.small().unwrap().data_bytes().unwrap();
                    assert!(now <= LIMIT, "{now} bytes, with a limit of {LIMIT}");
                }
                if tx {
                    let end = if r.below(3) == 0 { "ROLLBACK" } else { "COMMIT" };
                    // Its additions may meet another's at the end.
                    let got = run(&db, c, end);
                    assert!(matches!(got, Ok(_) | Err(Error::Deadlock)), "{got:?}");
                }
            }
        },
    );
    let (full, fine) = (full.load(SeqCst), fine.load(SeqCst));
    assert!(full > 300 && fine > 1_000 && small() - was > 500, "{full} refused, {fine} made, {} of them beside others", small() - was);
    {
        let d = db.read().unwrap();
        assert_eq!(d.open_transactions(), 0);
        assert_eq!(d.data_bytes().unwrap(), d.count_bytes(), "the count isn't what is there");
    }
    for id in 9..69 {
        ok(&db, 1, &format!("DELETE FROM t WHERE id = {id}"));
    }
    full_to_the_last_byte(&db, LIMIT, "n, s", "1, ", 20);
    sound(db, path, &["t"]);
}

/// A medium the test can still see after the database has taken it.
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

/// A small write whose change can't be put in the log is refused and leaves nothing.
#[test]
fn a_small_write_the_log_refuses_leaves_nothing() {
    let m = Shared::default();
    let db = Turns::new(Db::open_on(Box::new(m.clone())).unwrap().0);
    for s in ["CREATE TABLE t (n INT NOT NULL)", "CREATE INDEX by_n ON t (n)", "INSERT INTO t (n) VALUES (1),(2)", "UPDATE t SET n = 3 WHERE id = 1", "UPDATE t SET n = 4 WHERE id = 1"] {
        ok(&db, 1, s);
    }
    let small = |n: u32| {
        let s = shaped(&format!("UPDATE t SET n = {n} WHERE id = 1")).unwrap();
        db.small().unwrap().small(1, &s.stmt, Some(&s.fill)).expect("a small write")
    };
    small(5).unwrap();
    m.0.lock().unwrap().fail_append_after = Some(3);
    assert!(matches!(small(6), Err(Error::Log(_))));
    assert_eq!(rows(&db, 1, "SELECT n FROM t ORDER BY id"), [["5"], ["2"]]);
    assert_eq!(rows(&db, 1, "SELECT SUM(n) FROM t"), [["7"]]);
    assert_eq!(rows(&db, 1, "SELECT id FROM t WHERE n = 5"), [["1"]]);
    {
        let d = db.read().unwrap();
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
    // Nor is it counted: one that grows a row, one that shrinks it, a new row, one taken out.
    ok(&db, 1, "CREATE TABLE s (s TEXT)");
    ok(&db, 1, "INSERT INTO s (s) VALUES ('four')");
    db.alone().unwrap().set_size_limit(Some(10_000));
    for _ in 0..2 {
        ok(&db, 1, "UPDATE s SET s = 'four' WHERE id = 1");
        ok(&db, 1, "DELETE FROM s WHERE id = 99");
    }
    for q in ["UPDATE s SET s = 'longer' WHERE id = 1", "UPDATE s SET s = 'x' WHERE id = 1", "INSERT INTO s (s) VALUES ('new')", "DELETE FROM s WHERE id = 1"] {
        let s = shaped(q).unwrap();
        m.0.lock().unwrap().fail_append_after = Some(3);
        assert!(matches!(db.small().unwrap().small(1, &s.stmt, Some(&s.fill)), Some(Err(Error::Log(_)))), "{q}");
        let d = db.read().unwrap();
        assert_eq!(d.data_bytes().unwrap(), d.count_bytes(), "{q}");
    }
}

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
#[test]
fn small_writes_and_others_come_to_the_same() {
    the_same_all_along(false, false);
}

/// The same with a page file, where rows are read from it with a small cache,
/// and small writes go on while checkpoints are written.
#[test]
fn small_writes_while_checkpoints_are_written_come_to_the_same() {
    the_same_all_along(true, false);
}

/// The same with a size limit that some of them would pass: they are refused
/// alike, and both count alike all along.
#[test]
fn small_writes_and_others_keep_to_a_size_limit_alike() {
    the_same_all_along(false, true);
}

fn paged(path: &PathBuf) -> Db {
    Db::open_paged(Paging { cache: 4096, every: 0, ..Paging::new(path.with_extension("pages")) }, |_| Ok(Box::new(Disk::open(path, Flush::Never)?))).unwrap().0
}

fn the_same_all_along(pages: bool, limit: bool) {
    let kinds = ["BEGIN", "COMMIT", "INSERT", "UPDATE", "DELETE"];
    let (mut ran, mut reads, mut full) = ([0u32; 5], 0, 0);
    for seed in 1..=12u64 {
        let tables = ["CREATE TABLE t (k INT NOT NULL DEFAULT 5, c VARCHAR(20) NOT NULL DEFAULT 'c', d DECIMAL(8,2))", "CREATE INDEX by_k ON t (k)", "CREATE INDEX by_c ON t (c, k)", "INSERT INTO t (k, c, d) VALUES (1,'a',1.50),(2,'b',NULL),(3,'c',3),(4,'d',4)"];
        let ((a, path_a), (b, path_b)) = (made(&format!("a{seed}{pages}{limit}"), &tables), made(&format!("b{seed}{pages}{limit}"), &tables));
        let (a, path_a) = if pages {
            drop(a);
            (Turns::new(paged(&path_a)), path_a)
        } else {
            (a, path_a)
        };
        if limit {
            for d in [&a, &b] {
                let mut d = d.alone().unwrap();
                let now = d.count_bytes();
                d.set_size_limit(Some(now + 60 + 20 * seed));
            }
        }
        let (mut job, mut written, mut beside) = (None, 0, 0);
        let mut r = Rng(0x51_7cc1_b727 ^ (seed << 40));
        for step in 0..700 {
            let (c, id, n) = (1 + r.below(4), 1 + r.below(8), r.below(50));
            let sql = match r.below(26) {
                20 | 21 => format!("SELECT id, k, c, d FROM t WHERE id = {id}"),
                22 => format!("SELECT c, k + 1 FROM t WHERE id = {id} AND k > {n}"),
                23 => format!("SELECT SUM(k), COUNT(*), MAX(d) FROM t WHERE id BETWEEN {id} AND {}", id + r.below(6)),
                24 => format!("SELECT DISTINCT c FROM t WHERE id BETWEEN {id} AND {} ORDER BY c", id + r.below(6)),
                25 => format!("SELECT id, d FROM t WHERE id BETWEEN {} AND {id}", 1 + r.below(9)),
                0 | 1 => "BEGIN".to_string(),
                2..=4 => "COMMIT".to_string(),
                5 => "ROLLBACK".to_string(),
                6..=8 => format!("UPDATE t SET k = k + 1 WHERE id = {id}"),
                9 => format!("UPDATE t SET k = k - {n}, d = d + 0.25 WHERE id = {id}"),
                10 | 11 => format!("UPDATE t SET c = 'n{n}' WHERE id = {id}"),
                12 => format!("UPDATE t SET k = {n}, c = 'both' WHERE id = {id}"),
                13 => format!("UPDATE t SET k = 99999999999 WHERE id = {id}"),
                14 | 15 => format!("DELETE FROM t WHERE id = {id}"),
                16 | 17 => format!("INSERT INTO t (id, k, c, d) VALUES ({id}, {n}, 'put', 0.5)"),
                18 => format!("INSERT INTO t (k, c) VALUES ({n}, 'next')"),
                _ => format!("SELECT * FROM t WHERE k = {n} ORDER BY id"),
            };
            if pages {
                match job.take() {
                    None if a.read().unwrap().open_transactions() == 0 => job = Some((a.alone().unwrap().begin_checkpoint().unwrap(), step + 1 + r.below(40))),
                    Some((mut j, until)) if step >= until => {
                        j.write();
                        a.alone().unwrap().finish_checkpoint(&mut j).unwrap();
                        written += 1;
                    }
                    j => job = j,
                }
            }
            let was = a.read().unwrap().small_made();
            let one = once(&a, c, &sql);
            if a.read().unwrap().small_made() > was {
                ran[kinds.iter().position(|k| sql.starts_with(k)).expect("a kind")] += 1;
                beside += u32::from(job.is_some());
            }
            let other = {
                let (stmt, fill) = match shaped(&sql) {
                    Some(s) => (s.stmt, Some(s.fill)),
                    None => (parse(&sql).unwrap().remove(0), None),
                };
                match stmt {
                    Stmt::Select(_) => plainly(&b, c, &stmt, fill.as_ref()),
                    _ => b.alone().unwrap().run_kept(c, stmt, false, fill.as_ref()),
                }
            };
            assert_eq!(told(&one), told(&other), "seed {seed}, step {step}, connection {c}: {sql}");
            if limit {
                full += u32::from(matches!(one, Err(Error::Full(_))));
                let of = |d: &Turns<Db>| (d.read().unwrap().data_bytes().unwrap(), d.read().unwrap().count_bytes());
                assert_eq!((of(&a).0, of(&a).0), (of(&a).1, of(&b).0), "seed {seed}, step {step}, connection {c}: {sql}");
            }
            if step % 10 == 0 {
                for c in 1..=4 {
                    for q in ["SELECT * FROM t ORDER BY id", "SELECT COUNT(*), SUM(k), SUM(d) FROM t", "SELECT id FROM t WHERE k > 10 ORDER BY k, id"] {
                        assert_eq!(told(&once(&a, c, q)), told(&once(&b, c, q)), "seed {seed}, step {step}, connection {c}: {q}");
                    }
                }
            }
        }
        reads += a.read().unwrap().small_reads();
        for c in 1..=4 {
            for d in [&a, &b] {
                ok(d, c, if c % 2 == 0 { "ROLLBACK" } else { "SELECT 1" });
            }
        }
        for c in [1, 3] {
            assert_eq!(told(&once(&a, c, "COMMIT")), told(&once(&b, c, "COMMIT")));
        }
        let all = "SELECT * FROM t ORDER BY id";
        assert_eq!(rows(&a, 0, all), rows(&b, 0, all));
        if let Some((mut j, _)) = job {
            j.write();
            a.alone().unwrap().finish_checkpoint(&mut j).unwrap();
        }
        if pages {
            assert!(written > 3 && beside > 50, "seed {seed}: {written} checkpoints, {beside} small writes during them");
            sound_as(a, path_a, &["t"], paged);
        } else {
            sound(a, path_a, &["t"]);
        }
        sound(b, path_b, &["t"]);
    }
    eprintln!("ran as small writes: {kinds:?} {ran:?}, and {reads} reads beside them");
    assert!(!limit || full > 100, "only {full} were refused for their size");
    assert!(reads > 500, "only {reads} reads beside them");
    assert!(ran.iter().all(|n| *n > 20), "some kind hardly ran as a small write: {kinds:?} {ran:?}");
}

/// Transactions as sysbench's oltp_write_only makes them: an addition, a
/// change, and a row deleted and put in again. What was committed is there,
/// and nothing of what wasn't.
#[test]
fn whole_transactions_run_beside_others() {
    let (db, path) = made("whole-many", &["CREATE TABLE t (k INT NOT NULL, c INT NOT NULL, times INT NOT NULL)", "CREATE INDEX by_k ON t (k)"]);
    let count = 300;
    ok(&db, 0, &format!("INSERT INTO t (k, c, times) VALUES {}", vec!["(0, 0, 0)"; count].join(",")));
    let was = db.read().unwrap().small_made();
    let ended = AtomicU64::new(0);
    let got = all(|| ended.load(SeqCst) > 100, |c, r, stop| {
        let (mut done, mut ran, mut fresh) = (0i64, 0u64, 0i64);
        'next: while !stop.load(SeqCst) {
            let mut id = || 1 + r.below(count as u64);
            let (a, b, d) = (id(), id(), id());
            let back = r.below(5) == 0;
            let steps = [
                "BEGIN".to_string(),
                format!("UPDATE t SET k = k + 1 WHERE id = {a}"),
                format!("UPDATE t SET c = c + 1, times = times + 1 WHERE id = {b}"),
                format!("DELETE FROM t WHERE id = {d}"),
                format!("INSERT INTO t (id, k, c, times) VALUES ({d}, 0, 0, 0)"),
                "INSERT INTO t (k, c, times) VALUES (1, 0, 0)".to_string(),
                if back { "ROLLBACK" } else { "COMMIT" }.to_string(),
            ];
            for s in &steps {
                ran += 1;
                match run(&db, c, s) {
                    Ok(Output::Done { affected, .. }) => assert!(affected == 1 || !s.contains(" t "), "{s}: {affected}"),
                    Err(Error::Deadlock) => continue 'next,
                    o => panic!("{s}: {o:?}"),
                }
            }
            done += 1;
            fresh += i64::from(!back);
            ended.fetch_add(1, SeqCst);
        }
        (done, ran, fresh)
    });
    let (done, ran, fresh) = got.iter().fold((0, 0, 0), |x, g| (x.0 + g.0, x.1 + g.1, x.2 + g.2));
    let small = db.read().unwrap().small_made() - was;
    eprintln!("{done} transactions, {small} of about {ran} statements beside others");
    // By itself, every statement of them is a small write, however many there were before.
    for i in 0..1500 {
        for s in ["BEGIN".to_string(), "UPDATE t SET k = k + 1 WHERE id = 7".into(), format!("UPDATE t SET c = c + 1, times = times + 1 WHERE id = {}", 1 + i % 5), "DELETE FROM t WHERE id = 9".into(), "INSERT INTO t (id, k, c, times) VALUES (9, 0, 0, 0)".into(), "COMMIT".into()] {
            let was = db.read().unwrap().small_made();
            ok(&db, 1, &s);
            assert!(i < 5 || db.read().unwrap().small_made() > was, "round {i}: {s}");
        }
    }
    // Each committed one left one new row, and every row it deleted is back.
    assert_eq!(number(&db, 0, "SELECT COUNT(*) FROM t"), count as i64 + fresh);
    assert_eq!(number(&db, 0, "SELECT COUNT(*) FROM t WHERE c <> times"), 0);
    assert!(done > 100 && small * 2 > ran, "{done} transactions, {small} of {ran} statements beside others");
    sound(db, path, &["t"]);
}

/// A statement that must run as a small write.
fn beside(db: &Turns<Db>, conn: Conn, sql: &str) -> Output {
    let was = db.read().unwrap().small_made();
    let r = once(db, conn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    assert!(db.read().unwrap().small_made() > was, "not a small write: {sql}");
    r
}

/// The log refuses a COMMIT once: it is asked again, and all of the
/// transaction is there, once. It refuses twice: nothing of it is.
#[test]
fn a_commit_the_log_refuses_is_made_whole_or_not_at_all() {
    for twice in [false, true] {
        let m = Shared::default();
        let db = Turns::new(Db::open_on(Box::new(m.clone())).unwrap().0);
        for s in ["CREATE TABLE t (n INT NOT NULL, c INT NOT NULL)", "CREATE INDEX by_n ON t (n)", "INSERT INTO t (n, c) VALUES (1, 0),(2, 0),(3, 0)"] {
            ok(&db, 1, s);
        }
        for _ in 0..3 {
            for s in ["UPDATE t SET n = n + 0 WHERE id = 1", "UPDATE t SET c = 0 WHERE id = 2", "DELETE FROM t WHERE id = 99"] {
                ok(&db, 1, s);
            }
        }
        let all = "SELECT id, n, c FROM t ORDER BY id";
        let before = rows(&db, 1, all);
        for s in ["BEGIN", "UPDATE t SET n = n + 10 WHERE id = 1", "UPDATE t SET c = 7 WHERE id = 2", "DELETE FROM t WHERE id = 3", "INSERT INTO t (n, c) VALUES (4, 4)"] {
            beside(&db, 1, s);
        }
        m.0.lock().unwrap().fail_append_after = Some(3);
        assert!(db.small().unwrap().small(1, &Stmt::Commit, None).is_none(), "the other way is to ask again");
        if twice {
            m.0.lock().unwrap().fail_append_after = Some(3);
        }
        let r = db.alone().unwrap().run_as(1, Stmt::Commit, false);
        assert_eq!(matches!(r, Err(Error::Log(_))), twice, "{r:?}");
        let after = if twice { before } else { [["1", "11", "0"], ["2", "2", "7"], ["4", "4", "4"]].map(|r| r.map(String::from).to_vec()).to_vec() };
        for c in [1, 2] {
            assert_eq!(rows(&db, c, all), after, "twice: {twice}");
        }
        let sum: i64 = after.iter().map(|r| r[1].parse::<i64>().unwrap()).sum();
        assert_eq!(number(&db, 2, "SELECT SUM(n) FROM t"), sum);
        db.read().unwrap().check_kept().unwrap();
        db.read().unwrap().check_indexes().unwrap();
        drop(db);
        let again = Turns::new(Db::open_on(Box::new(m.clone())).unwrap().0);
        assert_eq!(rows(&again, 1, all), after, "from the log, twice: {twice}");
    }
}

/// Who waited for a transaction doesn't any more once it is committed. If it
/// were still noted, the two would seem to wait for each other later on.
#[test]
fn a_commit_others_wait_for_lets_them_go() {
    let (db, path) = made("waits", &["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1),(2)"]);
    for _ in 0..3 {
        ok(&db, 1, "UPDATE t SET n = 5 WHERE id = 1");
        ok(&db, 1, "UPDATE t SET n = 5 WHERE id = 2");
    }
    beside(&db, 2, "BEGIN");
    beside(&db, 2, "UPDATE t SET n = 22 WHERE id = 2");
    beside(&db, 1, "BEGIN");
    beside(&db, 1, "UPDATE t SET n = 11 WHERE id = 1");
    assert!(matches!(once(&db, 2, "UPDATE t SET n = 12 WHERE id = 1"), Err(Error::Blocked(_))));
    beside(&db, 1, "COMMIT");
    ok(&db, 1, "BEGIN");
    // 2 has yet to try again. 1 waits for it, and it for no one.
    let r = once(&db, 1, "UPDATE t SET n = 21 WHERE id = 2");
    assert!(matches!(r, Err(Error::Blocked(_))), "{r:?}");
    ok(&db, 2, "UPDATE t SET n = 12 WHERE id = 1");
    ok(&db, 2, "COMMIT");
    ok(&db, 1, "UPDATE t SET n = 21 WHERE id = 2");
    ok(&db, 1, "COMMIT");
    assert_eq!(rows(&db, 0, "SELECT n FROM t ORDER BY id"), [["12"], ["21"]]);
    sound(db, path, &["t"]);
}

/// The same as `the_last_change_to_a_row_is_the_last_in_the_log`, where each
/// change is committed by a COMMIT and all threads want the same row.
#[test]
fn the_last_commit_of_a_row_is_the_last_in_the_log() {
    let (db, path) = made("last-commit", &["CREATE TABLE t (n INT NOT NULL)"]);
    let count = 300;
    ok(&db, 0, &format!("INSERT INTO t (n) VALUES {}", vec!["(0)"; count].join(",")));
    for _ in 0..3 {
        ok(&db, 0, "UPDATE t SET n = 1 WHERE id = 1");
    }
    let start = std::sync::Barrier::new(THREADS as usize);
    std::thread::scope(|s| {
        for c in 1..=THREADS {
            let (db, start) = (&db, &start);
            s.spawn(move || {
                for id in 1..=count {
                    if id % 10 == 1 {
                        start.wait();
                    }
                    ok(db, c, "BEGIN");
                    // Again at once, and not after a sleep: to be there as it is let go.
                    while let Err(e) = once(db, c, &format!("UPDATE t SET n = {} WHERE id = {id}", 10 + c)) {
                        assert!(matches!(e, Error::Blocked(_)), "{e:?}");
                    }
                    ok(db, c, "COMMIT");
                }
            });
        }
    });
    sound(db, path, &["t"]);
}

/// A DELETE by id with more to its WHERE deletes only a row that has it all.
#[test]
fn a_delete_minds_all_of_its_conditions() {
    let (db, path) = made("delete", &["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1),(2),(3),(4),(5),(6)"]);
    for id in 1..=3 {
        ok(&db, 1, &format!("DELETE FROM t WHERE id = {id} AND n = {id}"));
    }
    let gone = |o: Output| matches!(o, Output::Done { affected: 1, .. });
    assert!(!gone(beside(&db, 1, "DELETE FROM t WHERE id = 4 AND n = 9")));
    assert!(gone(beside(&db, 1, "DELETE FROM t WHERE id = 5 AND n = 5")));
    assert_eq!(rows(&db, 1, "SELECT id FROM t ORDER BY id"), [["4"], ["6"]]);
    sound(db, path, &["t"]);
}

/// Automatic checkpoints come though everything is a small write: now and
/// then it is looked whether one is due, and one that had to wait for an open
/// transaction comes as soon as that ends.
#[test]
fn checkpoints_come_though_all_is_small() {
    let (db, path) = made("auto", &["CREATE TABLE t (n INT NOT NULL)", &format!("INSERT INTO t (n) VALUES {}", vec!["(0)"; 400].join(","))]);
    drop(db);
    let open = |path: &PathBuf| Db::open_paged(Paging { every: 200, ..Paging::new(path.with_extension("pages")) }, |_| Ok(Box::new(Disk::open(path, Flush::Never)?))).unwrap().0;
    let db = Turns::new(open(&path));
    for _ in 0..3 {
        ok(&db, 0, "UPDATE t SET n = 1 WHERE id = 1");
    }
    db.alone().unwrap().checkpoint().unwrap();
    let changed = || db.read().unwrap().changed();
    // As the server does after each small write. Whether it looked.
    let write = |c: Conn, sql: &str| {
        beside(&db, c, sql);
        let due = db.small().unwrap().look_due();
        if due {
            db.alone().unwrap().look();
        }
        due
    };
    let many = |c: Conn, from: u64| (from..from + 1500).filter(|i| write(c, &format!("UPDATE t SET n = {i} WHERE id = {}", 2 + i % 390))).count();
    let looked = many(1, 0);
    assert_eq!(looked, 1, "once in 1,024");
    let after = changed();
    assert!(after < 1000 && after > 0, "{after}");
    write(9, "BEGIN");
    write(9, "UPDATE t SET n = 5 WHERE id = 400");
    many(1, 2000);
    let waits = changed();
    assert!(waits >= 200, "none can be written while a transaction is open: {waits}");
    assert!(!write(1, "UPDATE t SET n = 7 WHERE id = 3"), "looked for nothing: it is still open");
    assert!(write(9, "COMMIT"), "one is due, and nothing is open any more");
    assert_eq!(changed(), 0, "the checkpoint came");
    assert!(!write(1, "UPDATE t SET n = 8 WHERE id = 3"), "one is no longer due");
    // The same where the open one is taken back: the next write looks.
    write(9, "BEGIN");
    write(9, "UPDATE t SET n = 6 WHERE id = 400");
    many(1, 4000);
    assert!(changed() >= 200, "none can be written while a transaction is open");
    ok(&db, 9, "ROLLBACK");
    assert!(write(1, "UPDATE t SET n = 9 WHERE id = 3"), "one is due, and nothing is open any more");
    assert_eq!(changed(), 0, "the checkpoint came after a rollback");
    sound_as(db, path, &["t"], open);
}

/// A connection waits to have a row that others add to. Until it has had its
/// turn, no one new adds to that row; other rows are written beside others.
#[test]
fn who_wants_a_row_to_itself_gets_it() {
    let (db, path) = made("wants", &["CREATE TABLE t (n INT NOT NULL, c INT NOT NULL)", "INSERT INTO t (n, c) VALUES (0,0),(0,0),(0,0)"]);
    let add = |id: u32| format!("UPDATE t SET n = n + 1 WHERE id = {id}");
    for _ in 0..3 {
        ok(&db, 1, &add(3));
        ok(&db, 1, "UPDATE t SET c = 1 WHERE id = 3");
    }
    beside(&db, 1, "BEGIN");
    beside(&db, 1, &add(1));
    beside(&db, 2, "BEGIN");
    beside(&db, 2, &add(1));
    assert!(matches!(once(&db, 3, "UPDATE t SET c = 5 WHERE id = 1"), Err(Error::Blocked(_))));
    // New ones wait behind it, in a transaction or not.
    beside(&db, 4, "BEGIN");
    assert!(matches!(once(&db, 4, &add(1)), Err(Error::Blocked(_))));
    assert!(matches!(once(&db, 5, &add(1)), Err(Error::Blocked(_))));
    // Another row, and who adds to this one already, go on.
    beside(&db, 6, &add(2));
    beside(&db, 1, &add(1));
    beside(&db, 1, "COMMIT");
    beside(&db, 2, "COMMIT");
    ok(&db, 3, "UPDATE t SET c = 5 WHERE id = 1");
    // It had its turn: they may.
    beside(&db, 5, &add(1));
    beside(&db, 4, &add(1));
    beside(&db, 4, "COMMIT");
    assert_eq!(rows(&db, 0, "SELECT n, c FROM t WHERE id < 3 ORDER BY id"), [["5", "5"], ["1", "0"]]);
    sound(db, path, &["t"]);
}

/// Whoever has to wait for a row is noted as waiting beside others too, and a
/// deadlock is seen whichever way each of the two came to wait.
#[test]
fn who_waits_is_noted_beside_others() {
    let (db, path) = made("noted", &["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1),(2),(3)"]);
    let set = |id: u32| shaped(&format!("UPDATE t SET n = 5{id} WHERE id = {id}")).unwrap();
    for _ in 0..3 {
        ok(&db, 1, "UPDATE t SET n = 53 WHERE id = 3");
    }
    // Waits beside others, or with the database alone.
    let wait = |c: Conn, id: u32, aside: bool| {
        let s = set(id);
        if aside {
            db.small().unwrap().small_or_wait(c, &s.stmt, Some(&s.fill))
        } else {
            Some(db.alone().unwrap().run_kept(c, s.stmt.clone(), false, Some(&s.fill)))
        }
    };
    for (one, two) in [(true, true), (true, false), (false, true)] {
        for c in [1, 2] {
            beside(&db, c, "BEGIN");
            beside(&db, c, &format!("UPDATE t SET n = {} WHERE id = {c}", 100 + c));
        }
        assert!(matches!(wait(1, 2, one), Some(Err(Error::Blocked(on))) if on == [2]));
        if two {
            // To take it back, the database is needed.
            assert!(wait(2, 1, true).is_none(), "a deadlock isn't waited out");
        }
        assert!(matches!(wait(2, 1, false), Some(Err(Error::Deadlock))));
        ok(&db, 1, "UPDATE t SET n = 52 WHERE id = 2");
        ok(&db, 1, "COMMIT");
        assert_eq!(rows(&db, 0, "SELECT n FROM t WHERE id < 3 ORDER BY id"), [["101"], ["52"]], "{one} {two}");
        ok(&db, 0, "UPDATE t SET n = 0 WHERE id = 1");
    }
    sound(db, path, &["t"]);
}

/// Money moved between accounts by many, some of it as additions kept apart
/// until COMMIT and some as whole changes. Every read of a span of ids, beside
/// them, finds the same sum: it sees all of a transaction or none of it. Reads
/// of one id by who isn't committed see their own change; no one else does.
#[test]
fn reads_beside_writes_see_whole_transactions() {
    let (db, path) = made("reads", &["CREATE TABLE a (n INT NOT NULL, moved INT NOT NULL)", &format!("INSERT INTO a (n, moved) VALUES {}", vec!["(1000, 0)"; 12].join(","))]);
    let (reads, moves) = (AtomicU64::new(0), AtomicU64::new(0));
    all(|| moves.load(SeqCst) > 100 && db.read().unwrap().small_reads() > 1000, |c, r, stop| {
        while !stop.load(SeqCst) {
            if c <= 4 {
                assert_eq!(number(&db, c, "SELECT SUM(n) FROM a WHERE id BETWEEN 1 AND 12"), 12_000, "half a transaction");
                let each: i64 = rows(&db, c, "SELECT id, n FROM a WHERE id BETWEEN 1 AND 12").iter().map(|x| x[1].parse::<i64>().unwrap()).sum();
                assert_eq!(each, 12_000, "the rows");
                // Never committed.
                assert_eq!(number(&db, c, &format!("SELECT moved FROM a WHERE id = {}", 1 + r.below(12))), 0);
                reads.fetch_add(3, SeqCst);
                continue;
            }
            let (from, to, n) = (1 + r.below(12), 1 + r.below(12), 1 + r.below(9));
            if from == to {
                continue;
            }
            ok(&db, c, "BEGIN");
            // An addition; and one that isn't, as it looks at the row as well.
            let steps = [format!("UPDATE a SET n = n - {n} WHERE id = {from}"), if r.below(2) == 0 { format!("UPDATE a SET n = n + {n} WHERE id = {to}") } else { format!("UPDATE a SET n = n + {n}, moved = moved * 1 WHERE id = {to}") }];
            let mut held = steps.iter().all(|s| match run(&db, c, s) {
                Ok(_) => true,
                Err(Error::Deadlock) => false,
                Err(e) => panic!("{s}: {e:?}"),
            });
            if held && r.below(4) == 0 {
                match run(&db, c, &format!("UPDATE a SET moved = {c} WHERE id = {to}")) {
                    Ok(_) => {
                        assert_eq!(number(&db, c, &format!("SELECT moved FROM a WHERE id = {to}")), c as i64, "its own change");
                        ok(&db, c, "ROLLBACK");
                        continue;
                    }
                    Err(Error::Deadlock) => held = false,
                    Err(e) => panic!("{e:?}"),
                }
            }
            if held {
                match run(&db, c, "COMMIT") {
                    Ok(_) => drop(moves.fetch_add(1, SeqCst)),
                    Err(Error::Deadlock) => {}
                    Err(e) => panic!("{e:?}"),
                }
            }
        }
    });
    let (reads, moves, small) = (reads.into_inner(), moves.into_inner(), db.read().unwrap().small_reads());
    eprintln!("{reads} reads, {small} of them beside {moves} transactions");
    assert!(moves > 100 && small > 1000 && small * 2 > reads, "{reads} reads, {small} beside {moves} transactions");
    sound(db, path, &["a"]);
}

/// A span of ids is copied a few rows at a time, while others write between.
/// It is still what was there at one moment: of one client's changes, each by
/// itself, no later one without those before; and of a transaction all or
/// nothing, whether it adds, changes, or takes out and puts back. The rows are
/// far apart in the span. Spans too wide to watch are asked as well.
#[test]
fn a_span_read_in_parts_is_of_one_moment() {
    let (db, path) = made("parts", &["CREATE TABLE a (n INT NOT NULL, c VARCHAR(120) NOT NULL)", &format!("INSERT INTO a (n, c) VALUES {}", vec![format!("(0, '{}')", "x".repeat(100)); 100].join(",")), "INSERT INTO a (id, n, c) VALUES (5000, 0, 'far')"]);
    let (reads, writes) = (AtomicU64::new(0), AtomicU64::new(0));
    all(|| writes.load(SeqCst) > 3000 && reads.load(SeqCst) > 3000, |c, r, stop| {
        while !stop.load(SeqCst) {
            if c <= 4 {
                let to = if r.below(4) == 0 { 5000 } else { 100 };
                let got: Vec<i64> = rows(&db, c, &format!("SELECT n, c FROM a WHERE id BETWEEN 1 AND {to}")).iter().map(|x| x[0].parse().unwrap()).collect();
                assert_eq!(got.len(), if to == 100 { 100 } else { 101 }, "a row is missing or comes twice");
                let at = |id: usize| got[id - 1];
                for w in [5, 6] {
                    // Rows w, w + 40 and w + 80 are changed in that order.
                    assert!(at(w) >= at(w + 40) && at(w + 40) >= at(w + 80), "a later change without one before it: {} {} {}", at(w), at(w + 40), at(w + 80));
                }
                for w in [7, 8] {
                    assert_eq!((at(w), at(w + 45)), (at(w + 90), at(w + 90)), "half a transaction");
                }
                reads.fetch_add(1, SeqCst);
                continue;
            }
            let (w, n) = (c, writes.fetch_add(1, SeqCst));
            if w <= 6 {
                for id in [w, w + 40, w + 80] {
                    ok(&db, c, &format!("UPDATE a SET n = n + 1 WHERE id = {id}"));
                }
                continue;
            }
            ok(&db, c, "BEGIN");
            for id in [w, w + 45, w + 90] {
                if n % 3 == 0 {
                    let was = number(&db, c, &format!("SELECT n FROM a WHERE id = {id}"));
                    ok(&db, c, &format!("DELETE FROM a WHERE id = {id}"));
                    ok(&db, c, &format!("INSERT INTO a (id, n, c) VALUES ({id}, {}, 'again')", was + 1));
                } else if n % 3 == 1 {
                    ok(&db, c, &format!("UPDATE a SET n = n + 1, c = 'whole' WHERE id = {id}"));
                } else {
                    ok(&db, c, &format!("UPDATE a SET n = n + 1 WHERE id = {id}"));
                }
            }
            ok(&db, c, if n % 7 == 0 { "ROLLBACK" } else { "COMMIT" });
        }
    });
    let small = db.read().unwrap().small_reads();
    assert!(small * 2 > reads.load(SeqCst), "{small} of {reads:?} were beside writes");
    sound(db, path, &["a"]);
}

/// A log that, while it is given something, has someone else look.
struct Looked {
    log: Shared,
    look: Look,
}
type Look = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

impl Medium for Looked {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.log.read_all()
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(f) = &*self.look.lock().unwrap() {
            f();
        }
        self.log.append(bytes)
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.log.truncate(len)
    }
}

/// What isn't in the log yet no other sees: neither a change by itself nor
/// one a COMMIT makes. The log may still refuse it.
#[test]
fn no_read_sees_what_the_log_has_not_got() {
    let look = Look::default();
    let db = Arc::new(Turns::new(Db::open_on(Box::new(Looked { log: Shared::default(), look: look.clone() })).unwrap().0));
    let one = "SELECT n FROM t WHERE id = 1";
    for s in ["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1),(2)", "UPDATE t SET n = 1 WHERE id = 1", "UPDATE t SET n = n + 0 WHERE id = 1", "DELETE FROM t WHERE id = 9", one, one] {
        ok(&db, 1, s);
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (d, s) = (Arc::downgrade(&db), seen.clone());
    *look.lock().unwrap() = Some(Box::new(move || {
        let (d, s) = (d.upgrade().unwrap(), s.clone());
        std::thread::spawn(move || {
            let was = d.small().unwrap().small_reads();
            let got = ["SELECT n FROM t WHERE id = 1", "SELECT n FROM t WHERE id = 2", "SELECT n FROM t WHERE id = 3"].map(|q| rows(&d, 2, q).concat().concat());
            assert!(d.small().unwrap().small_reads() > was, "it wasn't beside");
            s.lock().unwrap().push(got.join(","));
        })
        .join()
        .unwrap();
    }));
    let saw = || std::mem::take(&mut *seen.lock().unwrap());
    beside(&db, 1, "UPDATE t SET n = 5 WHERE id = 1");
    assert_eq!(saw(), ["1,2,"], "a change by itself");
    beside(&db, 1, "INSERT INTO t (n) VALUES (3)");
    assert_eq!(saw(), ["5,2,"], "a row put in");
    beside(&db, 1, "DELETE FROM t WHERE id = 2");
    assert_eq!(saw(), ["5,2,3"], "a row taken out");
    beside(&db, 1, "BEGIN");
    beside(&db, 1, "UPDATE t SET n = n + 10 WHERE id = 1");
    beside(&db, 1, "UPDATE t SET n = 30 WHERE id = 3");
    beside(&db, 1, "COMMIT");
    assert_eq!(saw(), ["5,,3"], "a COMMIT");
    *look.lock().unwrap() = None;
    assert_eq!(rows(&db, 2, "SELECT n FROM t ORDER BY id"), [["15"], ["30"]]);
}

/// Reads of every shape near those that go beside writes give what the
/// ordinary way gives, whichever way they go.
#[test]
fn a_read_beside_writes_gives_what_any_read_does() {
    let (db, path) = made(
        "kinds",
        &[
            "CREATE TABLE t (n INT NOT NULL, c VARCHAR(20), d DECIMAL(8,2))",
            "CREATE TABLE owner (n INT NOT NULL)",
            "CREATE TABLE under IN owner (n INT NOT NULL)",
            &format!("INSERT INTO t (n, c, d) VALUES {}", (0..2500).map(|i| format!("({}, 'c{}', {}.25)", i % 97, i % 7, i % 50)).collect::<Vec<_>>().join(",")),
            "INSERT INTO owner (n) VALUES (1),(2),(3)",
            "INSERT INTO under (owner_id, n) VALUES (1, 10),(3, 30),(2, 20)",
            "DELETE FROM t WHERE id = 7",
        ],
    );
    // Whether it goes beside writes, once it is known.
    let kinds = [
        (true, "SELECT * FROM t WHERE id = 5"),
        (true, "SELECT n AS x, c FROM t WHERE id = 7"),
        (true, "SELECT c FROM t WHERE id = 5 AND n = 3"),
        (true, "SELECT n FROM t WHERE id = 5 LIMIT 1"),
        (true, "SELECT n FROM t WHERE id = 5 LIMIT 0"),
        (true, "SELECT n FROM t WHERE id = 5 LIMIT 3 OFFSET 1"),
        (true, "SELECT n FROM t WHERE id = 5 LIMIT 2 OFFSET 0"),
        (true, "SELECT COUNT(*) FROM t WHERE id = 5"),
        (true, "SELECT COUNT(*), SUM(n), MIN(d), MAX(c) FROM t WHERE id BETWEEN 1 AND 100"),
        (true, "SELECT DISTINCT c FROM t WHERE id BETWEEN 5 AND 60 ORDER BY c"),
        (true, "SELECT c, SUM(d) FROM t WHERE id BETWEEN 5 AND 60 GROUP BY c ORDER BY c"),
        (true, "SELECT id FROM t WHERE id BETWEEN 60 AND 5"),
        (true, "SELECT id, n FROM t WHERE id BETWEEN 2400 AND 9000 AND n > 50 ORDER BY n, id"),
        (true, "SELECT n FROM owner WHERE id = 2"),
        // More rows than are copied while others wait.
        (false, "SELECT COUNT(*), SUM(n) FROM t WHERE id BETWEEN 1 AND 1500"),
        // Rows under an owner, and those that own some.
        (false, "SELECT n FROM under WHERE id = 2"),
        (false, "SELECT n FROM owner WHERE id BETWEEN 1 AND 3"),
        (false, "SELECT n, (SELECT COUNT(*) FROM under WHERE owner_id = 1) FROM owner WHERE id = 1"),
        (false, "SELECT a.n FROM t a JOIN t b ON b.id = a.id WHERE a.id = 5"),
        (false, "SELECT id FROM t WHERE n = 5 ORDER BY id"),
        (false, "SELECT SUM(n) FROM t"),
    ];
    let same = |c: Conn, when: &str| {
        for (goes, q) in kinds {
            let s = shaped(q);
            let (stmt, fill) = match &s {
                Some(s) => (s.stmt.clone(), Some(&s.fill)),
                None => (parse(q).unwrap().remove(0), None),
            };
            let want = plainly(&db, c, &stmt, fill);
            let was = db.read().unwrap().small_reads();
            let got = once(&db, c, q);
            assert_eq!(told(&got), told(&want), "{when}, connection {c}: {q}");
            assert_eq!(db.read().unwrap().small_reads() > was, goes && when != "under a rule", "{when}, connection {c}: {q}");
        }
    };
    same(1, "nothing open");
    // Others' changes, of rows read by one id and by many: none is seen.
    for s in ["BEGIN", "UPDATE t SET n = 90, c = 'open' WHERE id = 5", "DELETE FROM t WHERE id = 6", "INSERT INTO t (id, n, c) VALUES (7, 1, 'new')", "UPDATE owner SET n = 9 WHERE id = 2"] {
        ok(&db, 2, s);
    }
    same(1, "another's open");
    assert_eq!(rows(&db, 1, "SELECT n FROM t WHERE id = 5"), [["4"]]);
    // Its own are.
    same(2, "its own open");
    assert_eq!(rows(&db, 2, "SELECT n FROM t WHERE id = 5"), [["90"]]);
    ok(&db, 2, "COMMIT");
    same(1, "committed");
    // What it adds is kept apart until COMMIT, and it sees it.
    for _ in 0..2 {
        ok(&db, 2, "UPDATE t SET n = n + 1 WHERE id = 9");
    }
    ok(&db, 2, "BEGIN");
    ok(&db, 2, "UPDATE t SET n = n + 1 WHERE id = 9");
    let q = "SELECT n FROM t WHERE id = 9";
    assert_eq!((number(&db, 1, q), number(&db, 2, q)), (10, 11));
    assert_eq!((number(&db, 1, "SELECT SUM(n) FROM t WHERE id BETWEEN 9 AND 9"), number(&db, 2, "SELECT SUM(n) FROM t WHERE id BETWEEN 9 AND 9")), (10, 11));
    ok(&db, 2, "COMMIT");
    // One rule over every row, not yet in the rows.
    ok(&db, 1, "UPDATE t SET n = n + 1000");
    same(1, "under a rule");
    assert_eq!(number(&db, 1, q), 1011);
    sound(db, path, &["t", "owner", "under"]);
}

/// A row changed to what it was is still its transaction's until that ends,
/// and others read it meanwhile.
#[test]
fn a_row_changed_to_what_it_was_is_held() {
    let (db, path) = made("same", &["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (5),(6)"]);
    for _ in 0..3 {
        ok(&db, 1, "UPDATE t SET n = 7 WHERE id = 2");
    }
    beside(&db, 1, "BEGIN");
    beside(&db, 1, "UPDATE t SET n = 5 WHERE id = 1");
    for s in ["UPDATE t SET n = 8 WHERE id = 1", "UPDATE t SET n = n + 1 WHERE id = 1", "DELETE FROM t WHERE id = 1"] {
        assert!(matches!(once(&db, 2, s), Err(Error::Blocked(on)) if on == [1]), "{s}");
    }
    assert_eq!(rows(&db, 2, "SELECT n FROM t WHERE id = 1"), [["5"]]);
    beside(&db, 1, "COMMIT");
    ok(&db, 2, "UPDATE t SET n = 8 WHERE id = 1");
    assert_eq!(rows(&db, 1, "SELECT n FROM t WHERE id = 1"), [["8"]]);
    sound(db, path, &["t"]);
}

/// A read beside writes goes by the table as it is now, not as it was when
/// the same statement was read before.
#[test]
fn a_read_beside_writes_goes_by_the_table_as_it_is() {
    let (db, path) = made("altered", &["CREATE TABLE t (n INT NOT NULL, m INT NOT NULL)", "INSERT INTO t (n, m) VALUES (5, 50),(6, 60)"]);
    let (one, span) = ("SELECT * FROM t WHERE id = 1", "SELECT * FROM t WHERE id BETWEEN 1 AND 2");
    let both = || [rows(&db, 1, one), rows(&db, 1, span)];
    both();
    let was = db.read().unwrap().small_reads();
    assert_eq!(both(), [vec![vec!["1", "5", "50"]], vec![vec!["1", "5", "50"], vec!["2", "6", "60"]]]);
    assert_eq!(db.read().unwrap().small_reads(), was + 2, "both beside writes");
    for (change, want) in [
        ("ALTER TABLE t ADD COLUMN x INT NOT NULL DEFAULT 9", [vec![vec!["1", "5", "50", "9"]], vec![vec!["1", "5", "50", "9"], vec!["2", "6", "60", "9"]]]),
        ("ALTER TABLE t DROP COLUMN n", [vec![vec!["1", "50", "9"]], vec![vec!["1", "50", "9"], vec!["2", "60", "9"]]]),
    ] {
        ok(&db, 1, change);
        for _ in 0..3 {
            assert_eq!(both(), want, "{change}");
        }
    }
    ok(&db, 1, "DROP TABLE t");
    for q in [one, span] {
        assert!(once(&db, 1, q).is_err(), "{q}: the table is gone");
    }
    ok(&db, 1, "CREATE TABLE t (z INT NOT NULL)");
    ok(&db, 1, "INSERT INTO t (z) VALUES (3)");
    assert_eq!(both(), [[["1", "3"]], [["1", "3"]]], "another of that name");
    sound(db, path, &["t"]);
}

/// Rows under an owner are deleted beside others too, and their owner's
/// totals with them, as when the database is had alone.
#[test]
fn a_row_under_an_owner_is_deleted_as_if_alone() {
    let tables = ["CREATE TABLE o (n INT NOT NULL)", "CREATE TABLE l IN o (v INT NOT NULL)", "CREATE INDEX by_v ON l (v)", "INSERT INTO o (n) VALUES (1),(2)", "INSERT INTO l (o_id, v) VALUES (1,10),(1,20),(2,30),(2,40),(1,50),(2,60),(1,70)"];
    let ((a, path_a), (b, path_b)) = (made("under", &tables), made("under", &tables));
    let alone = |c: Conn, sql: &str| {
        let s = shaped(sql);
        match s {
            Some(s) => b.alone().unwrap().run_kept(c, s.stmt, false, Some(&s.fill)),
            None => b.alone().unwrap().run_as(c, parse(sql).unwrap().remove(0), false),
        }
    };
    for _ in 0..3 {
        ok(&a, 1, "DELETE FROM l WHERE id = 99");
    }
    let was = a.read().unwrap().small_made();
    for (c, s) in [(1, "DELETE FROM l WHERE id = 2"), (1, "BEGIN"), (1, "DELETE FROM l WHERE id = 3"), (2, "DELETE FROM l WHERE id = 5"), (1, "ROLLBACK"), (1, "BEGIN"), (1, "DELETE FROM l WHERE id = 4"), (1, "DELETE FROM l WHERE id = 6"), (1, "COMMIT"), (2, "DELETE FROM l WHERE id = 4")] {
        assert_eq!(told(&run(&a, c, s)), told(&alone(c, s)), "{s}");
        for c in [1, 2, 3] {
            for q in ["SELECT id, o_id, v FROM l ORDER BY id", "SELECT o.id, COUNT(l.id), SUM(l.v) FROM o LEFT JOIN l ON l.o_id = o.id GROUP BY o.id ORDER BY o.id", "SELECT COUNT(*), SUM(v) FROM l WHERE o_id = 1", "SELECT id FROM l WHERE v > 15 ORDER BY v"] {
                assert_eq!(told(&run(&a, c, q)), told(&alone(c, q)), "after {s}, connection {c}: {q}");
            }
        }
    }
    assert!(a.read().unwrap().small_made() >= was + 8, "they went beside others");
    sound(a, path_a, &["o", "l"]);
    sound(b, path_b, &["o", "l"]);
}

/// An INSERT that waits, with no id given: what each try takes of the ids.
#[test]
fn ids_a_waiting_insert_takes() {
    let (db, path) = made("burn", &["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1)"]);
    ok(&db, 1, "BEGIN");
    db.alone().unwrap().run_as(1, parse("SELECT COUNT(*) FROM t WHERE n > 0").unwrap().remove(0), true).unwrap();
    for _ in 0..1000 {
        assert!(matches!(once(&db, 2, "INSERT INTO t (n) VALUES (2)"), Err(Error::Blocked(_))));
    }
    assert_eq!(db.read().unwrap().next_id("t"), Some(2), "a try uses no id up");
    ok(&db, 1, "COMMIT");
    ok(&db, 2, "INSERT INTO t (n) VALUES (2)");
    sound(db, path, &["t"]);
}

/// A read beside writes copies so many rows at most, and rows that others
/// changed count too: more is read the ordinary way, with the same answer.
#[test]
fn rows_others_changed_count_towards_the_most_read_beside() {
    let (db, path) = made("most", &["CREATE TABLE t (n INT NOT NULL)", &format!("INSERT INTO t (n) VALUES {}", vec!["(1)"; 1500].join(","))]);
    ok(&db, 1, "BEGIN");
    for id in 1..=600 {
        ok(&db, 1, &format!("UPDATE t SET n = 2 WHERE id = {id}"));
    }
    // The first of a shape makes its plan.
    ok(&db, 2, "SELECT n FROM t WHERE id BETWEEN 1 AND 2");
    for (to, beside) in [(900, true), (900, true), (1400, false), (1400, false)] {
        let was = db.read().unwrap().small_reads();
        assert_eq!(rows(&db, 2, &format!("SELECT n FROM t WHERE id BETWEEN 1 AND {to}")), vec![["1"]; to], "to {to}");
        assert_eq!(db.read().unwrap().small_reads() > was, beside, "to {to}");
    }
    ok(&db, 1, "ROLLBACK");
    sound(db, path, &["t"]);
}

/// An id of 0 asks for the next one, as in MySQL, where the connection
/// doesn't say otherwise: that is given beside others too. One that means 0
/// is for the other way, which refuses it.
#[test]
fn an_id_of_zero_is_the_next_one_beside_others() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE t (id INT NOT NULL AUTO_INCREMENT, n INT NOT NULL, PRIMARY KEY (id)); INSERT INTO t (n) VALUES (1), (2)").unwrap();
    let db = Turns::new(d);
    let insert = |id: &str, n: u32, zero: bool| {
        let stmt = beenga_engine::sql::parse(&format!("INSERT INTO t (id, n) VALUES ({id}, {n})")).unwrap().remove(0);
        db.small().unwrap().small_for(1, &stmt, None, false, zero).map(|r| match r.unwrap() {
            Output::Done { affected: 1, last_id, .. } => last_id,
            o => panic!("{o:?}"),
        })
    };
    assert_eq!(insert("0", 3, true), Some(Some(3)));
    assert_eq!(insert("'0'", 4, true), Some(Some(4)));
    assert_eq!(insert("0", 5, false), None, "it means 0");
    assert_eq!(insert("9", 9, false), Some(Some(9)));
    assert_eq!(insert("NULL", 10, false), Some(Some(10)));
    assert_eq!(insert("0", 11, true), Some(Some(11)));
    let mut d = db.alone().unwrap();
    d.set_zero_is_next(false);
    assert!(d.execute("INSERT INTO t (id, n) VALUES (0, 5)").is_err());
    d.set_zero_is_next(true);
    assert_eq!(format!("{:?}", d.execute("SELECT id, n FROM t ORDER BY id").unwrap()).matches("Int(").count(), 14, "seven rows");
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
}
