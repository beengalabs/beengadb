//! Checkpoints written while the database goes on: what is put
//! aside is written with no lock, and the maps then go on from the file.

use beenga_engine::db::{Db, Paging, SaveJob};
use beenga_engine::log::{Disk, Flush};
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("beenga-background-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn pages(&self) -> PathBuf {
        self.0.join("db.pages")
    }
    fn open(&self, every: u64) -> Db {
        let log = self.0.join("db.log");
        let p = Paging { cache: 200_000, every, ..Paging::new(self.pages()) };
        Db::open_paged(p, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TABLES: [&str; 5] = [
    "CREATE TABLE league (name TEXT NOT NULL)",
    "CREATE TABLE member IN league (points BIGINT NOT NULL, tag TEXT, INDEX by_points (points))",
    "CREATE TABLE score IN member (n BIGINT NOT NULL)",
    "CREATE TABLE note (body TEXT, n BIGINT, INDEX by_n (n))",
    "CREATE TOP LIST best ON league BY SUM(member.points)",
];

/// Reads that go through every kind of map, some by index, some by total.
fn all(d: &mut Db) -> Vec<String> {
    [
        "SELECT * FROM league ORDER BY id",
        "SELECT * FROM member ORDER BY id",
        "SELECT * FROM score ORDER BY id",
        "SELECT * FROM note ORDER BY id",
        "SELECT id FROM member WHERE points >= 40 AND points < 90 ORDER BY points, id",
        "SELECT id FROM note WHERE n >= 10 AND n < 30 ORDER BY n, id",
        "SELECT league_id, COUNT(*), SUM(points) FROM member GROUP BY league_id ORDER BY league_id",
        "SELECT SUM(points), COUNT(*) FROM member",
        "SELECT member_id, SUM(n) FROM score GROUP BY member_id ORDER BY member_id",
        "SELECT MAX(id) FROM member",
        "SELECT league.id, SUM(member.points) AS p FROM league JOIN member ON member.league_id = league.id GROUP BY league.id ORDER BY p DESC LIMIT 5",
    ]
    .iter()
    .map(|q| match d.execute(q) {
        Ok(o) => format!("{:?}", o.rows()),
        Err(e) => format!("{e}"),
    })
    .collect()
}

fn statement(r: &mut Rng, open: bool) -> Vec<String> {
    let (l, m, n) = (1 + r.below(12), 1 + r.below(900), r.below(100));
    vec![match r.below(24) {
        0..=4 => format!("INSERT INTO member (league_id, points, tag) VALUES ({l}, {n}, '{}')", "t".repeat(r.below(300) as usize)),
        5..=7 => format!("UPDATE member SET points = points + {n} WHERE id = {m}"),
        8 | 9 => format!("UPDATE member SET points = points + 1 WHERE league_id = {l}"),
        10 => "UPDATE member SET points = points + 1".into(),
        11 => format!("UPDATE member SET points = 5 WHERE league_id = {l} AND points > {n}"),
        12 | 13 => format!("DELETE FROM member WHERE id = {m}"),
        14 => format!("INSERT INTO score (member_id, n) SELECT id, {n} FROM member WHERE league_id = {l}"),
        15 | 16 => format!("INSERT INTO note (body, n) VALUES ('{}', {n})", "b".repeat(r.below(2000) as usize)),
        17 => format!("UPDATE member SET league_id = {l} WHERE id = {m}"),
        18 => format!("DELETE FROM note WHERE n = {n}"),
        19 => "DROP INDEX by_n ON note".into(),
        20 => "CREATE INDEX by_n ON note (n)".into(),
        21 => "DROP TABLE note".into(),
        22 => "CREATE TABLE note (body TEXT, n BIGINT, INDEX by_n (n))".into(),
        _ => return vec![if open { if r.below(2) == 0 { "ROLLBACK" } else { "COMMIT" } } else { "BEGIN" }.into()],
    }]
}

/// Statements of every kind go on while a checkpoint is written and after it
/// is finished, tables and indexes dropped, made again and rolled back among
/// them. The database answers as one in memory does, at every point; so does
/// it opened again from its files at any of them.
#[test]
fn everything_goes_on_while_a_checkpoint_is_written() {
    let one = |seed: u64| {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let dir = Dir::new(&format!("all{seed}"));
        let (mut d, mut want) = (dir.open(0), Db::in_memory());
        for s in TABLES {
            d.execute(s).unwrap();
            want.execute(s).unwrap();
        }
        for s in [format!("INSERT INTO league (name) VALUES {}", vec!["('l')"; 12].join(", ")), format!("INSERT INTO member (league_id, points, tag) VALUES {}", (0..600).map(|i| format!("({}, {}, '{}')", i % 12 + 1, i % 97, "x".repeat(i % 200))).collect::<Vec<_>>().join(", "))] {
            d.execute(&s).unwrap();
            want.execute(&s).unwrap();
        }
        let (mut open, mut done, mut undone) = (false, 0, 0);
        let mut some = |d: &mut Db, want: &mut Db, r: &mut Rng, n: u64, open: &mut bool| {
            for _ in 0..n {
                for s in statement(r, *open) {
                    let (a, b) = (d.execute(&s), want.execute(&s));
                    assert_eq!(a.is_ok(), b.is_ok(), "seed {seed}: {s}: {:?} {:?}", a.err(), b.err());
                    match s.as_str() {
                        "BEGIN" => *open = true,
                        "COMMIT" => *open = false,
                        "ROLLBACK" => {
                            *open = false;
                            undone += 1;
                        }
                        _ => {}
                    }
                }
            }
        };
        for round in 0..25 {
            let when = format!("seed {seed}, round {round}");
            let n = r.below(40);
            some(&mut d, &mut want, &mut r, n, &mut open);
            if open {
                d.execute("COMMIT").unwrap();
                want.execute("COMMIT").unwrap();
                open = false;
            }
            let mut job = d.begin_checkpoint().unwrap();
            assert!(d.checkpoint().is_err() && d.checkpoint_running(), "one at a time");
            assert_eq!(all(&mut d), all(&mut want), "{when}: begun");
            // Written by another thread, while statements run here.
            let t = std::thread::spawn(move || {
                job.write();
                job
            });
            let n = r.below(60);
            some(&mut d, &mut want, &mut r, n, &mut open);
            assert_eq!(all(&mut d), all(&mut want), "{when}: being written");
            let mut job = t.join().unwrap();
            // On disk and not yet taken up: as a crash here would leave it.
            if round % 5 == 0 && !open {
                let copy = Dir::new(&format!("copy{seed}"));
                for f in ["db.log", "db.pages"] {
                    std::fs::copy(dir.0.join(f), copy.0.join(f)).unwrap();
                }
                assert_eq!(all(&mut copy.open(0)), all(&mut want), "{when}: opened before it was finished");
            }
            let c = d.finish_checkpoint(&mut job).unwrap();
            drop(job);
            done += u32::from(!c.written.fresh);
            assert_eq!(all(&mut d), all(&mut want), "{when}: finished");
            let n = r.below(30);
            some(&mut d, &mut want, &mut r, n, &mut open);
            if open && r.below(2) == 0 {
                d.execute("ROLLBACK").unwrap();
                want.execute("ROLLBACK").unwrap();
                open = false;
            }
            assert_eq!(all(&mut d), all(&mut want), "{when}: after");
            if r.below(4) == 0 && !open {
                drop(d);
                d = dir.open(0);
                assert!(d.page_note().is_none(), "{:?}", d.page_note());
                assert_eq!(all(&mut d), all(&mut want), "{when}: opened again");
            }
        }
        assert!(done > 5 && undone > 5, "{done} added to a file, {undone} rolled back");
    };
    std::thread::scope(|s| {
        for seed in 1..=8 {
            s.spawn(move || one(seed));
        }
    });
}

/// An index or a table dropped in a transaction that is open when the
/// checkpoint finishes, and comes back by ROLLBACK after it: it stands on the
/// new file, not on pages the next checkpoint writes over.
#[test]
fn what_a_rollback_brings_back_is_on_the_new_file() {
    let dir = Dir::new("undo");
    let (mut d, mut want) = (dir.open(0), Db::in_memory());
    fn both(d: &mut Db, want: &mut Db, s: &str) {
        d.execute(s).unwrap();
        want.execute(s).unwrap();
    }
    for s in TABLES {
        both(&mut d, &mut want, s);
    }
    both(&mut d, &mut want, &format!("INSERT INTO note (body, n) VALUES {}", (0..4000).map(|i| format!("('{}', {})", "b".repeat(100), i % 50)).collect::<Vec<_>>().join(", ")));
    d.checkpoint().unwrap();
    for (drop, i) in [("DROP INDEX by_n ON note", 1), ("DROP TABLE note", 2)] {
        both(&mut d, &mut want, "UPDATE note SET n = n + 1 WHERE id < 2000 AND n > 7");
        let mut job = d.begin_checkpoint().unwrap();
        both(&mut d, &mut want, "BEGIN");
        both(&mut d, &mut want, drop);
        job.write();
        d.finish_checkpoint(&mut job).unwrap();
        both(&mut d, &mut want, "ROLLBACK");
        // These write over what the first one freed.
        for _ in 0..3 {
            both(&mut d, &mut want, &format!("UPDATE note SET body = '{}' WHERE id > {i}", "c".repeat(100 + i)));
            d.checkpoint().unwrap();
        }
        d.drop_cache();
        let q = "SELECT COUNT(*), SUM(id) FROM note WHERE n = 20";
        assert_eq!(d.execute(q).unwrap().rows(), want.execute(q).unwrap().rows(), "{drop}");
    }
}

/// A checkpoint that can't be written loses nothing: what it put aside still
/// answers, and the next one writes it and what came after.
#[test]
fn a_checkpoint_that_fails_is_tried_again() {
    let dir = Dir::new("fails");
    let (mut d, mut want) = (dir.open(0), Db::in_memory());
    let mut both = |d: &mut Db, s: &str| {
        d.execute(s).unwrap();
        want.execute(s).unwrap();
        assert_eq!(all(d), all(&mut want), "{s}");
    };
    for s in TABLES {
        both(&mut d, s);
    }
    both(&mut d, "INSERT INTO league (name) VALUES ('a'), ('b')");
    both(&mut d, &format!("INSERT INTO member (league_id, points) VALUES {}", (0..500).map(|i| format!("({}, {i})", i % 2 + 1)).collect::<Vec<_>>().join(", ")));
    both(&mut d, "UPDATE member SET points = points + 3 WHERE league_id = 2");
    // A first file is written beside where it goes, then moved there: not onto a folder.
    std::fs::create_dir_all(dir.pages().join("in the way")).unwrap();
    for _ in 0..2 {
        let mut job = d.begin_checkpoint().unwrap();
        both(&mut d, "UPDATE member SET points = points + 1 WHERE league_id = 1");
        both(&mut d, "DELETE FROM member WHERE id = 7 OR id = 8");
        both(&mut d, "INSERT INTO member (league_id, points) VALUES (1, 7)");
        job.write();
        assert!(d.finish_checkpoint(&mut job).is_err());
        both(&mut d, "UPDATE member SET points = points + 1 WHERE league_id = 2");
        assert!(!d.checkpoint_running());
    }
    std::fs::remove_dir_all(dir.pages()).unwrap();
    d.checkpoint().unwrap();
    assert_eq!(d.changed(), 0, "what came after it is written too");
    both(&mut d, "DELETE FROM member WHERE id = 9");
    drop(d);
    let mut d = dir.open(0);
    assert_eq!(d.replayed(), 1);
    both(&mut d, "UPDATE member SET points = points + 1 WHERE league_id = 1");
}

/// Automatic checkpoints handed to a thread that is in no hurry: statements
/// are answered with one waiting to be written, and only one is begun.
#[test]
fn automatic_checkpoints_are_handed_over() {
    let dir = Dir::new("auto");
    let mut d = dir.open(500);
    d.execute("CREATE TABLE t (n BIGINT NOT NULL)").unwrap();
    let (tx, rx) = channel::<SaveJob>();
    let tx = Mutex::new(tx);
    d.write_checkpoints_by(move |job| tx.lock().unwrap().send(job).unwrap());
    let d = Arc::new(Mutex::new(d));
    let add = |n: u64| {
        for i in 0..n {
            d.lock().unwrap().execute(&format!("INSERT INTO t (n) VALUES ({i})")).unwrap();
        }
    };
    add(2000);
    let mut job = rx.try_recv().expect("one was begun");
    assert!(rx.try_recv().is_err(), "and only one");
    assert_eq!(d.lock().unwrap().page_note(), None, "nor was another tried");
    job.write();
    let c = d.lock().unwrap().finish_checkpoint(&mut job).unwrap();
    assert!(c.held_ms <= c.ms && c.entries < 2000, "{c:?}");
    assert!(d.lock().unwrap().changed() > 500);
    add(1);
    assert!(rx.try_recv().is_ok(), "the next is begun once the first is finished");
    assert_eq!(d.lock().unwrap().execute("SELECT COUNT(*), MAX(id) FROM t").unwrap().rows()[0].iter().map(|v| format!("{v:?}")).collect::<Vec<_>>(), ["Int(2001)", "Int(2001)"]);
}

/// A bulk rule over a table of many blocks with nothing else changed: it is
/// in the blocks written, and in no others.
#[test]
fn a_rule_alone_is_written() {
    let dir = Dir::new("rule");
    let (mut d, mut want) = (dir.open(0), Db::in_memory());
    let rows = |n: usize| format!("INSERT INTO member (league_id, points, tag) VALUES {}", (0..n).map(|i| format!("({}, {}, '{}')", i % 12 + 1, i % 97, "x".repeat(700))).collect::<Vec<_>>().join(", "));
    for s in TABLES.iter().map(|s| s.to_string()).chain([format!("INSERT INTO league (name) VALUES {}", vec!["('l')"; 12].join(", ")), rows(6000), rows(6000)]) {
        d.execute(&s).unwrap();
        want.execute(&s).unwrap();
    }
    let first = d.checkpoint().unwrap();
    for l in [7, 1, 12] {
        let s = format!("UPDATE member SET points = points + 5 WHERE league_id = {l}");
        d.execute(&s).unwrap();
        want.execute(&s).unwrap();
        let c = d.checkpoint().unwrap();
        assert!(c.written.pages < first.written.pages / 3, "{c:?} after {first:?}");
        assert_eq!(all(&mut d), all(&mut want), "league {l}");
    }
    drop(d);
    assert_eq!(all(&mut dir.open(0)), all(&mut want));
}

/// A checkpoint that meets a damaged block fails and is heard of. Once the
/// block can be read, the next writes what changed, not the whole file.
#[test]
fn a_damaged_block_fails_the_checkpoint_that_reads_it() {
    let dir = Dir::new("bad");
    let mut d = dir.open(0);
    d.execute("CREATE TABLE t (n BIGINT NOT NULL, s TEXT)").unwrap();
    d.execute(&format!("INSERT INTO t (n, s) VALUES {}", (0..8000).map(|i| format!("({i}, '{}')", "s".repeat(500))).collect::<Vec<_>>().join(", "))).unwrap();
    d.checkpoint().unwrap();
    d.execute("UPDATE t SET s = 'short' WHERE id = 4000").unwrap();
    d.drop_cache();
    let whole = std::fs::read(dir.pages()).unwrap();
    let mut job = d.begin_checkpoint().unwrap();
    d.execute("UPDATE t SET s = 'after' WHERE id = 4001").unwrap();
    d.drop_cache();
    let mut hurt = whole.clone();
    hurt[2 * 16384..].iter_mut().step_by(4096).for_each(|b| *b ^= 1);
    std::fs::write(dir.pages(), hurt).unwrap();
    job.write();
    let e = d.finish_checkpoint(&mut job).unwrap_err().to_string();
    assert!(e.contains("couldn't be read"), "{e}");
    std::fs::write(dir.pages(), &whole).unwrap();
    let c = d.checkpoint().unwrap();
    assert!(!c.written.fresh && c.written.blocks < 10, "{c:?}");
    assert_eq!(d.changed(), 0);
    drop(d);
    let mut d = dir.open(0);
    assert!(d.page_note().is_none() && d.replayed() == 0, "{:?}", d.page_note());
    assert_eq!(format!("{:?}", d.execute("SELECT s FROM t WHERE id >= 4000 AND id < 4002 ORDER BY id").unwrap().rows()), "[[Text(\"short\")], [Text(\"after\")]]");
}

/// With group commit, what a checkpoint stands for is safe in the log before
/// the pages are: else a crash leaves pages that are ahead of their log.
#[test]
fn the_log_is_safe_before_the_pages() {
    let dir = Dir::new("log");
    let log = dir.0.join("db.log");
    let mut d = Db::open_paged(Paging { every: 0, ..Paging::new(dir.pages()) }, |_| Ok(Box::new(Disk::open(&log, Flush::System)?))).unwrap().0;
    let g = d.group_commit().expect("a log that syncs");
    d.execute("CREATE TABLE t (n BIGINT NOT NULL)").unwrap();
    d.execute("INSERT INTO t (n) VALUES (1), (2)").unwrap();
    let upto = g.written();
    assert!(g.synced() < upto, "nobody has waited for it");
    let mut job = d.begin_checkpoint().unwrap();
    assert!(g.synced() < upto, "nor did beginning");
    job.write();
    assert!(g.synced() >= upto);
    d.finish_checkpoint(&mut job).unwrap();
}

/// The larger the cache, the fewer checkpoints, within bounds; and what a
/// server with little memory does stays as it was.
#[test]
fn how_often_a_checkpoint_comes_goes_by_the_cache() {
    use beenga_engine::db::Paging;
    let every = |mb: usize| Paging::every_for(mb << 20);
    assert_eq!([0, 1, 64, 250].map(every), [200_000; 4]);
    assert_eq!([251, 1000, 2500, 8023, 1 << 20].map(every), [200_800, 800_000, 2_000_000, 2_000_000, 2_000_000]);
    let new = Paging::new("x");
    assert_eq!(new.every, Paging::every_for(new.cache));
}
