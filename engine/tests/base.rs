//! Old history deleted: a base stands for the log before it.
#![cfg(unix)]

use beenga_engine::base::{due, fold, Due, is_half_way, put_in_place, Look, Sender, Taker};
use beenga_engine::follow::Feed;
use beenga_engine::db::{Db, Paging};
use beenga_engine::log::{Disk, Medium};
use beenga_engine::parts::on_cut;
use beenga_engine::{Flush, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("beenga-base-{name}-{}-{}", std::process::id(), N.fetch_add(1, SeqCst)));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn at(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
    fn parts(&self) -> Vec<String> {
        let Ok(l) = std::fs::read_dir(self.at("data.parts")) else { return vec![] };
        let mut v: Vec<_> = l.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Everything in the folder, as a crash now would leave it.
fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.path().is_dir() {
            copy(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

#[cfg(feature = "crypto")]
fn both() -> Vec<Look> {
    vec![Look(None), Look(Some(beenga_engine::sealed::Keys::generate().unwrap().to_bytes()))]
}
#[cfg(not(feature = "crypto"))]
fn both() -> Vec<Look> {
    vec![Look(None)]
}

fn medium(log: &Path, look: &Look, hint: Option<&[u8]>) -> std::io::Result<Box<dyn Medium + Send>> {
    let disk = Disk::open(log, Flush::System)?;
    #[cfg(feature = "crypto")]
    if let (Some(kb), None) = (&look.0, hint) {
        use beenga_engine::sealed::{Keys, Sealed};
        return Ok(Box::new(Sealed::open_or_create(disk, &Keys::from_bytes(kb)?)?));
    }
    look.medium(Box::new(disk), hint)
}

fn try_open(d: &Dir, look: &Look) -> Result<Db, String> {
    let log = d.at("data");
    let p = Paging { every: 0, part: 1, keys: look.pages().unwrap(), base: Some(d.at("data.base")), ..Paging::new(d.at("data.pages")) };
    Db::open_paged(p, |h| medium(&log, look, h)).map(|x| x.0).map_err(|e| e.to_string())
}
fn open(d: &Dir, look: &Look) -> Db {
    try_open(d, look).unwrap()
}

fn all(db: &mut Db) -> Vec<Vec<Value>> {
    ["SELECT id, n, c FROM a ORDER BY id", "SELECT id, a_id, n FROM b ORDER BY id", "SELECT COUNT(*), SUM(n) FROM b", "SELECT id FROM a WHERE n = 3 ORDER BY id"].iter().flat_map(|q| db.execute(q).unwrap().rows().to_vec()).collect()
}

fn start(db: &mut Db) {
    db.execute("CREATE TABLE a (n INT NOT NULL, c VARCHAR(400) NOT NULL, KEY (n))").unwrap();
    db.execute("CREATE TABLE b IN a (n INT NOT NULL)").unwrap();
}

/// Rows put in, changed and taken out, in each round, with a checkpoint and so a cut at its end.
fn round(db: &mut Db, r: u64) {
    let mut go = |s: String| drop(db.execute(&s).unwrap_or_else(|e| panic!("{s}: {e}")));
    for i in r * 10..r * 10 + 10 {
        go(format!("INSERT INTO a (n, c) VALUES ({}, 'plain words {}')", i % 5, "x".repeat(200 + i as usize % 90)));
        go(format!("INSERT INTO b (a_id, n) SELECT MAX(id), {i} FROM a"));
        go(format!("UPDATE a SET n = n + 1 WHERE id = {}", 1 + i % 4));
    }
    go(format!("DELETE FROM b WHERE n = {}", r * 10 + 3));
    if r == 1 {
        go("ALTER TABLE a ADD COLUMN later INT NULL".into());
    }
    go("CHECKPOINT".into());
}

/// As a normal start, and as one whose page file is gone: the same rows, and
/// it goes on from there. On copies.
fn holds(d: &Dir, look: &Look, want: &[Vec<Value>], what: &str) {
    for pages in [true, false] {
        let c = Dir::new("holds");
        copy(&d.0, &c.0);
        if !pages {
            let _ = std::fs::remove_file(c.at("data.pages"));
        }
        let mut db = try_open(&c, look).unwrap_or_else(|e| panic!("{what}, page file {pages}: {e}"));
        assert_eq!(all(&mut db), want, "{what}, page file {pages}");
        round(&mut db, 9);
        let more = all(&mut db);
        drop(db);
        assert_eq!(all(&mut open(&c, look)), more, "{what}, page file {pages}, gone on");
    }
}

/// Folded again and again as it goes on: always the same rows as in a
/// database never folded, and only the parts still needed are there.
#[test]
fn history_goes_and_every_row_stays() {
    for look in both() {
        let (d, never) = (Dir::new("goes"), Dir::new("never"));
        let (mut db, mut n) = (open(&d, &look), open(&never, &look));
        start(&mut db);
        start(&mut n);
        for r in 0..8 {
            round(&mut db, r);
            round(&mut n, r);
            let head = db.head();
            // Beside the open database, as the server does it.
            let f = fold(&d.at("data"), &look).unwrap();
            if r > 0 && r % 2 == 1 {
                assert!(f.is_some_and(|f| f.parts > 0 && f.bytes > 0), "round {r}: nothing went");
            }
            assert_eq!(db.head(), head);
            assert!(d.parts().len() <= 3, "{:?}", d.parts());
            assert_eq!(all(&mut db), all(&mut n));
            holds(&d, &look, &all(&mut n), &format!("round {r}"));
        }
        assert_eq!(never.parts().len(), 8);
        assert_eq!(db.head().unwrap().0, n.head().unwrap().0);
        // Worth it only once there is more history than was asked to be kept, and than rows.
        let (at, pages) = (never.at("data"), never.at("data.pages"));
        let older = std::fs::read_dir(never.at("data.parts")).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum::<u64>();
        let with = older + std::fs::metadata(&at).unwrap().len();
        let rows = std::fs::metadata(&pages).unwrap().len();
        let is = |most: u64| due(&at, &pages, most, &look).unwrap();
        assert_eq!((is(1 << 30), is(with), is(with - 1)), (Due::Nothing, Due::Nothing, if with - 1 > rows { Due::Checkpoint } else { Due::Nothing }));
        if older > rows {
            assert_eq!((is(older - 1), is(older)), (Due::Base, Due::Checkpoint));
        }
        // Folded, what is left can go only after the next checkpoint.
        fold(&at, &look).unwrap().unwrap();
        assert_ne!(is(0), Due::Base);
        let most = std::fs::metadata(&at).unwrap().len();
        for i in 0..3000 {
            n.execute(&format!("UPDATE a SET n = {i}, c = '{}' WHERE id = 1", "v".repeat(300))).unwrap();
        }
        assert_eq!(is(most), Due::Checkpoint);
        n.checkpoint().unwrap();
        assert_eq!(is(most), Due::Base);
        // Nothing of it can be read without the keys.
        let base = std::fs::read(d.at("data.base")).unwrap();
        assert_eq!(base.windows(11).any(|w| w == b"plain words"), look.0.is_none());
    }
}

/// Stopped by a crash or refused by the disk at any step, with a base there
/// already: nothing is lost, and the next time does it.
#[test]
fn a_crash_at_any_step_of_a_fold_loses_nothing() {
    for look in both() {
        let d = Dir::new("crash");
        let mut db = open(&d, &look);
        start(&mut db);
        (0..3).for_each(|r| round(&mut db, r));
        fold(&d.at("data"), &look).unwrap().unwrap();
        (3..7).for_each(|r| round(&mut db, r));
        // Some that no checkpoint has.
        db.execute("UPDATE a SET n = 3 WHERE id = 5").unwrap();
        let want = all(&mut db);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut stop = 0;
        loop {
            stop += 1;
            let c = Dir::new("stop");
            copy(&d.0, &c.0);
            let left = Dir::new("left");
            let (s, from, to, mut at) = (seen.clone(), c.0.clone(), left.0.clone(), 0);
            s.lock().unwrap().clear();
            on_cut(Some(Box::new(move |step| {
                at += 1;
                s.lock().unwrap().push(step);
                if at < stop {
                    return Ok(());
                }
                copy(&from, &to);
                Err(std::io::Error::other("refused on purpose"))
            })));
            let r = fold(&c.at("data"), &look);
            on_cut(None);
            let last = seen.lock().unwrap().last().copied().unwrap();
            if r.is_ok() {
                assert!(seen.lock().unwrap().iter().filter(|s| **s == 15).count() > 1, "several parts go: {:?}", seen.lock().unwrap());
                break;
            }
            for (x, what) in [(&left, "crashed"), (&c, "refused")] {
                holds(x, &look, &want, &format!("{what} at {last}, the {stop}th"));
                // Enough is there for the next time, unless all but the deleting was done.
                if last < 14 {
                    fold(&x.at("data"), &look).unwrap().unwrap();
                    holds(x, &look, &want, &format!("{what} at {last}, and done after"));
                }
            }
        }
        let mut steps = seen.lock().unwrap().clone();
        steps.dedup();
        assert_eq!(steps, [10, 11, 13, 14, 15]);
    }
}

/// The page file in use is of an earlier place than the base: the log it
/// needs stays. One from long before, put there by someone, isn't believed.
#[test]
fn an_older_page_file_is_no_loss() {
    for look in both() {
        let d = Dir::new("older");
        let mut db = open(&d, &look);
        start(&mut db);
        round(&mut db, 0);
        let old = std::fs::read(d.at("data.pages")).unwrap();
        (1..4).for_each(|r| round(&mut db, r));
        for i in 0..20 {
            db.execute(&format!("INSERT INTO a (n, c) VALUES ({i}, 'after the checkpoint')")).unwrap();
        }
        let want = all(&mut db);
        fold(&d.at("data"), &look).unwrap().unwrap();
        holds(&d, &look, &want, "after a checkpoint");
        drop(db);
        let c = Dir::new("started");
        copy(&d.0, &c.0);
        let db = open(&c, &look);
        assert!(db.page_note().is_none(), "the page file in use was no use: {:?}", db.page_note());
        drop(db);
        std::fs::write(d.at("data.pages"), &old).unwrap();
        let mut db = open(&d, &look);
        assert_eq!(all(&mut db), want);
        assert!(db.page_note().is_some_and(|n| n.contains("data.base")), "{:?}", db.page_note());
    }
}

/// A damaged base is never the reason to delete anything, and never opened as
/// if it were whole.
#[test]
fn a_damaged_base_is_found() {
    for look in both() {
        let d = Dir::new("damaged");
        let mut db = open(&d, &look);
        start(&mut db);
        (0..3).for_each(|r| round(&mut db, r));
        fold(&d.at("data"), &look).unwrap().unwrap();
        (3..6).for_each(|r| round(&mut db, r));
        let want = all(&mut db);
        drop(db);
        let whole = std::fs::read(d.at("data.base")).unwrap();
        // The other header is empty in a fresh file, and the ends of blocks are zeros.
        let places: Vec<usize> = (0..whole.len() / 16384).filter(|p| *p != 1).map(|p| p * 16384 + 40).collect();
        assert!(places.len() > 4);
        for at in places {
            let mut bad = whole.clone();
            bad[at] ^= 1;
            std::fs::write(d.at("data.base"), &bad).unwrap();
            let had = d.parts();
            assert!(fold(&d.at("data"), &look).is_err(), "byte {at}");
            assert_eq!(d.parts(), had, "byte {at}");
            // The page file is whole: a start needs no base.
            let c = Dir::new("whole");
            copy(&d.0, &c.0);
            assert_eq!(all(&mut open(&c, &look)), want);
            drop(c);
            let c = Dir::new("alone");
            copy(&d.0, &c.0);
            std::fs::remove_file(c.at("data.pages")).unwrap();
            let e = try_open(&c, &look).err().unwrap_or_else(|| panic!("byte {at}: opened"));
            assert!(e.contains("Put a backup back"), "byte {at}: {e}");
        }
        std::fs::write(d.at("data.base"), &whole).unwrap();
        fold(&d.at("data"), &look).unwrap().unwrap();
        holds(&d, &look, &want, "whole again");
    }
}

/// Clients commit and the log is cut while history is deleted, over and over:
/// what was called safe is there after a crash at any such moment.
#[test]
fn commits_go_on_beside_folds() {
    for look in both() {
        let d = Dir::new("beside");
        let mut db = open(&d, &look);
        let group = db.group_commit().unwrap();
        start(&mut db);
        db.execute(&format!("INSERT INTO a (n, c) VALUES {}", ["(0, 'z')"; 4].join(","))).unwrap();
        group.wait(group.written()).unwrap();
        let (db, stop, made) = (Mutex::new(db), AtomicBool::new(false), AtomicU64::new(0));
        let safe: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(0)).collect();
        let mut went = 0;
        std::thread::scope(|s| {
            for c in 0..4 {
                let (db, stop, made, safe, group) = (&db, &stop, &made, &safe, &group);
                s.spawn(move || {
                    while !stop.load(SeqCst) {
                        let upto = {
                            let mut d = db.lock().unwrap();
                            d.execute(&format!("UPDATE a SET n = n + 1, c = '{}' WHERE id = {}", "k".repeat(200), c + 1)).unwrap();
                            if made.fetch_add(1, SeqCst) % 40 == 39 {
                                d.checkpoint().unwrap();
                            }
                            group.written()
                        };
                        group.wait(upto).unwrap();
                        safe[c].fetch_add(1, SeqCst);
                    }
                });
            }
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for i in 0..15 {
                    // Enough for two cuts, however busy the machine.
                    let from = made.load(SeqCst);
                    while made.load(SeqCst) < from + 90 {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    if let Some(f) = fold(&d.at("data"), &look).unwrap() {
                        went += f.parts;
                    }
                    let had: Vec<u64> = safe.iter().map(|x| x.load(SeqCst)).collect();
                    // A crash leaves the files of one moment: nothing is written while they are copied.
                    let c = Dir::new("then");
                    {
                        let _still = db.lock().unwrap();
                        group.wait(group.written()).unwrap();
                        copy(&d.0, &c.0);
                    }
                    if i % 2 == 0 {
                        std::fs::remove_file(c.at("data.pages")).unwrap();
                    }
                    let mut x = open(&c, &look);
                    for (i, n) in had.iter().enumerate() {
                        let got: u64 = x.execute(&format!("SELECT n FROM a WHERE id = {}", i + 1)).unwrap().rows()[0][0].to_string().parse().unwrap();
                        assert!(got >= *n, "row {}: {got}, and {n} were safe", i + 1);
                    }
                }
            }));
            stop.store(true, SeqCst);
            done.unwrap();
        });
        assert!(went > 10, "only {went} parts went");
    }
}

/// What `d` has as its base, sent to `to` in pieces of about `most` bytes.
/// `harm` may change them on the way.
fn send(d: &Dir, look: &Look, to: &Path, theirs: &Look, most: usize, harm: &dyn Fn(&mut Vec<Vec<u8>>)) -> std::io::Result<u64> {
    let mut s = Sender::new(&d.at("data.base"), &look.pages()?)?;
    let mut all = Vec::new();
    loop {
        let some = s.next(most)?;
        if some.is_empty() {
            break;
        }
        all.extend(some);
    }
    harm(&mut all);
    let (mut t, mut last) = (Taker::new(to, theirs)?, Vec::new());
    for p in all {
        if Taker::is_last(&p) {
            last = p;
        } else {
            t.take(&p)?;
        }
    }
    t.finish(&last)
}

/// A database made of another's base, with other keys or none, is that one:
/// it takes the changes after it, goes on, is cut, folded, backed up and put back.
#[test]
fn a_base_is_sent_to_a_server_with_other_keys() {
    use beenga_engine::backup::{backup, restore};
    for look in both() {
        for theirs in both() {
            for most in [1, 10_000, 1 << 30] {
                let (d, t) = (Dir::new("sender"), Dir::new("taker"));
                let mut db = open(&d, &look);
                let g = db.group_commit().unwrap();
                start(&mut db);
                // More than a block of every kind.
                for k in 0..30 {
                    db.execute(&format!("INSERT INTO a (n, c) VALUES {}", (0..100).map(|i| format!("({}, 'plain words {}')", (k * i) % 7, "y".repeat(300 + i % 50))).collect::<Vec<_>>().join(","))).unwrap();
                }
                (0..3).for_each(|r| round(&mut db, r));
                g.wait(g.written()).unwrap();
                fold(&d.at("data"), &look).unwrap().unwrap();
                let at_base = db.head().unwrap();
                (3..5).for_each(|r| round(&mut db, r));
                g.wait(g.written()).unwrap();
                assert_eq!(send(&d, &look, &t.at("data"), &theirs, most, &|_| ()).unwrap(), at_base.0);
                for f in ["data", "data.base"] {
                    let bytes = std::fs::read(t.at(f)).unwrap();
                    assert_eq!(bytes.windows(11).any(|w| w == b"plain words"), f == "data.base" && theirs.0.is_none(), "{f}");
                }
                let mut two = open(&t, &theirs);
                assert_eq!(two.head().unwrap(), at_base);
                // The rest, as a standby takes it.
                let mut feed: Feed = db.feed_after_base().unwrap().unwrap();
                assert_eq!(feed.at(), at_base, "it starts at the base");
                loop {
                    let some = feed.next(g.synced(), 7, 1 << 20).unwrap();
                    if some.is_empty() {
                        break;
                    }
                    two.take_sent(&some, &feed.at().1).unwrap();
                }
                assert_eq!(two.head(), db.head());
                assert_eq!(all(&mut two), all(&mut db));
                (5..8).for_each(|r| {
                    round(&mut db, r);
                    round(&mut two, r)
                });
                let want = all(&mut db);
                holds(&t, &theirs, &want, "sent");
                assert!(fold(&t.at("data"), &theirs).unwrap().unwrap().parts > 0);
                holds(&t, &theirs, &want, "sent, and folded");
                let (b, back) = (Dir::new("b"), Dir::new("back"));
                backup(&t.at("data"), &b.at("x"), &theirs).unwrap();
                restore(&b.at("x"), &back.at("data"), &theirs).unwrap();
                assert_eq!(all(&mut open(&back, &theirs)), want);
            }
        }
    }
}

/// Anything lost, changed, doubled or out of order on the way is found, and
/// no database is said to be there.
#[test]
fn a_base_harmed_on_the_way_is_refused() {
    for look in both() {
        let d = Dir::new("harm");
        let mut db = open(&d, &look);
        start(&mut db);
        (0..3).for_each(|r| round(&mut db, r));
        fold(&d.at("data"), &look).unwrap().unwrap();
        let n = std::cell::Cell::new(0);
        send(&d, &look, &Dir::new("ok").at("data"), &look, 1 << 20, &|p| n.set(p.len())).unwrap();
        assert!(n.get() > 8);
        for i in 0..n.get() {
            let kinds: [(&str, &dyn Fn(&mut Vec<Vec<u8>>)); 5] = [
                ("gone", &|p| drop(p.remove(i))),
                ("twice", &|p| p.insert(i, p[i].clone())),
                ("a byte", &|p| {
                    let at = p[i].len() / 2;
                    p[i][at] ^= 1;
                }),
                ("short", &|p| {
                    p[i].pop();
                }),
                ("in another order", &|p| {
                    let j = (i + 1) % p.len();
                    p.swap(i, j)
                }),
            ];
            for (what, f) in kinds {
                // The hash again changes nothing: it is said once more.
                // Nor does its place.
                if i == n.get() - 1 && ["twice", "in another order"].contains(&what) || i == n.get() - 2 && what == "in another order" {
                    continue;
                }
                let t = Dir::new("harmed");
                assert!(send(&d, &look, &t.at("data"), &look, 1 << 20, f).is_err(), "piece {i}: {what}");
            }
        }
    }
}

/// One main database put in the place of another, stopped at any step: the
/// next start finishes it, with the new one there and the old one kept whole.
#[test]
fn a_main_database_is_replaced_whatever_stops_it() {
    for look in both() {
        let (d, new) = (Dir::new("old"), Dir::new("new"));
        let (mut a, mut b) = (open(&d, &look), open(&new, &look));
        start(&mut a);
        start(&mut b);
        (0..3).for_each(|r| round(&mut a, r));
        fold(&d.at("data"), &look).unwrap().unwrap();
        (3..7).for_each(|r| round(&mut b, r));
        let (was, want) = (all(&mut a), all(&mut b));
        drop((a, b));
        std::fs::create_dir_all(d.at("dbs/shop")).unwrap();
        std::fs::write(d.at("dbs/shop/data"), "another").unwrap();
        copy(&new.0, &d.at("coming"));
        let steps = std::rc::Rc::new(std::cell::Cell::new(0));
        for stop in 1.. {
            let c = Dir::new("swap");
            copy(&d.0, &c.0);
            steps.set(0);
            let n = steps.clone();
            on_cut(Some(Box::new(move |_| {
                n.set(n.get() + 1);
                if n.get() == stop { Err(std::io::Error::other("stopped")) } else { Ok(()) }
            })));
            let r = put_in_place(&c.at("data"), &c.at("coming"), &c.at("aside"));
            on_cut(None);
            assert_eq!(r.is_ok(), steps.get() < stop);
            // A crash may come twice.
            if r.is_err() && is_half_way(&c.at("coming")) {
                put_in_place(&c.at("data"), &c.at("coming"), &c.at("aside")).unwrap();
            }
            assert!(!is_half_way(&c.at("coming")));
            assert_eq!(all(&mut open(&c, &look)), want, "stopped at {stop}");
            let old = Dir::new("kept");
            copy(&c.at("aside"), &old.0);
            assert_eq!(all(&mut open(&old, &look)), was, "stopped at {stop}: the old one");
            assert_eq!(std::fs::read(c.at("dbs/shop/data")).unwrap(), b"another");
            if r.is_ok() {
                assert!(stop > 10);
                break;
            }
        }
    }
}

/// Ids that were given out and taken back leave the page file and the history
/// with another next id. That is no difference between them.
#[test]
fn ids_given_out_for_nothing_dont_stop_a_fold() {
    for look in both() {
        let d = Dir::new("ids");
        let mut db = open(&d, &look);
        start(&mut db);
        (0..3).for_each(|r| round(&mut db, r));
        for c in [1, 2] {
            db.run_as(c, beenga_engine::sql::parse("BEGIN").unwrap().remove(0), false).unwrap();
            db.run_as(c, beenga_engine::sql::parse("INSERT INTO a (n, c) VALUES (1, 'never')").unwrap().remove(0), false).unwrap();
        }
        db.run_as(1, beenga_engine::sql::parse("ROLLBACK").unwrap().remove(0), false).unwrap();
        db.run_as(2, beenga_engine::sql::parse("ROLLBACK").unwrap().remove(0), false).unwrap();
        db.execute("UPDATE a SET n = 4 WHERE id = 1").unwrap();
        db.checkpoint().unwrap();
        let want = all(&mut db);
        fold(&d.at("data"), &look).unwrap().unwrap();
        holds(&d, &look, &want, "ids");
    }
}

/// Another process may still be at it, for a server that was killed: the
/// second leaves it alone, and what the first makes is whole.
#[test]
fn one_base_is_made_at_a_time() {
    let look = Look(None);
    let d = Dir::new("one");
    let mut db = open(&d, &look);
    start(&mut db);
    (0..3).for_each(|r| round(&mut db, r));
    let want = all(&mut db);
    let (data, tried) = (d.at("data"), Arc::new(AtomicU64::new(0)));
    let (n, k) = (tried.clone(), data.clone());
    on_cut(Some(Box::new(move |step| {
        if step < 13 {
            let k = k.clone();
            let e = std::thread::spawn(move || fold(&k, &Look(None)).unwrap_err().to_string()).join().unwrap();
            assert!(e.contains("another process"), "{e}");
            n.fetch_add(1, SeqCst);
        }
        Ok(())
    })));
    fold(&data, &look).unwrap().unwrap();
    on_cut(None);
    assert_eq!(tried.load(SeqCst), 2);
    holds(&d, &look, &want, "one at a time");
}

/// The same few rows changed all the time: automatic checkpoints go by how
/// many rows changed and never come, and the log would grow for ever. Asked
/// for, one comes, and once no transaction is open.
#[test]
fn a_long_log_of_few_rows_is_cut_when_asked() {
    let d = Dir::new("few");
    let data = d.at("data");
    let mut db = Db::open_paged(Paging { every: 1000, part: 20_000, ..Paging::new(d.at("data.pages")) }, |_| Ok(Box::new(Disk::open(&data, Flush::System)?))).unwrap().0;
    start(&mut db);
    db.execute("INSERT INTO a (n, c) VALUES (0, 'x')").unwrap();
    db.ask_checkpoint();
    assert!(d.parts().is_empty() && !d.at("data.pages").exists(), "nothing to cut yet");
    let more = |db: &mut Db| (0..300).for_each(|_| drop(db.execute(&format!("UPDATE a SET n = n + 1, c = '{}'", "w".repeat(200))).unwrap()));
    more(&mut db);
    assert!(d.parts().is_empty(), "it was cut unasked");
    let say = |db: &mut Db, s: &str| drop(db.run_as(7, beenga_engine::sql::parse(s).unwrap().remove(0), false).unwrap());
    say(&mut db, "BEGIN");
    say(&mut db, "INSERT INTO b (a_id, n) VALUES (1, 1)");
    db.ask_checkpoint();
    assert!(d.parts().is_empty(), "with a transaction open");
    say(&mut db, "COMMIT");
    assert_eq!(d.parts().len(), 1);
    more(&mut db);
    assert_eq!(d.parts().len(), 1, "one was asked for, and more came");
    db.ask_checkpoint();
    assert_eq!(d.parts().len(), 2);
}

/// A page file that is whole, and says something else than the log: a row in
/// it has one letter changed. No history goes on its word.
#[test]
fn a_page_file_that_says_something_else_is_no_base() {
    use beenga_engine::pages::{Opened, Sending, Taking};
    for look in both() {
        for before in [false, true] {
            let d = Dir::new("other");
            let mut db = open(&d, &look);
            start(&mut db);
            (0..3).for_each(|r| round(&mut db, r));
            if before {
                fold(&d.at("data"), &look).unwrap().unwrap();
                (3..6).for_each(|r| round(&mut db, r));
            }
            let want = all(&mut db);
            drop(db);
            let (pages, right) = (d.at("data.pages"), d.at("right"));
            std::fs::rename(&pages, &right).unwrap();
            let keys = look.pages().unwrap();
            let mut from = Sending::new(Opened::open(&right, &keys, 0, 0).unwrap());
            let (mut to, mut changed) = (Taking::new(&pages, &keys).unwrap(), 0);
            let blob = loop {
                let mut p = from.next_piece().unwrap().unwrap();
                if let Some(i) = p.windows(11).position(|w| w == b"plain words").filter(|_| changed == 0) {
                    p[i] = b'P';
                    changed += 1;
                }
                if let Some(b) = to.take(&p).unwrap() {
                    break b;
                }
            };
            to.finish(&blob).unwrap();
            assert_eq!(changed, 1);
            let (parts, base) = (d.parts(), std::fs::read(d.at("data.base")).ok());
            assert!(!parts.is_empty());
            let e = fold(&d.at("data"), &look).expect_err("a base of other rows").to_string();
            assert!(e.contains("No history is deleted"), "{e}");
            assert_eq!((d.parts(), std::fs::read(d.at("data.base")).ok()), (parts, base));
            std::fs::rename(&right, &pages).unwrap();
            holds(&d, &look, &want, "nothing was lost");
            fold(&d.at("data"), &look).unwrap().unwrap();
            holds(&d, &look, &want, "with the right one");
        }
    }
}

/// What is written for a new base comes back harmed from the disk. The history
/// is too long to be compared with it, so reading it again is what finds that.
#[test]
fn a_new_base_the_disk_harmed_is_not_used() {
    let look = Look(None);
    let d = Dir::new("harmed");
    let mut db = open(&d, &look);
    start(&mut db);
    round(&mut db, 0);
    db.execute("CREATE TABLE big (t LONGTEXT NOT NULL)").unwrap();
    db.execute("INSERT INTO big (t) VALUES ('first')").unwrap();
    for i in 0..70 {
        db.execute(&format!("UPDATE big SET t = '{}'", char::from(b'a' + i % 26).to_string().repeat(1 << 20))).unwrap();
    }
    db.execute("DELETE FROM big").unwrap();
    db.execute("CHECKPOINT").unwrap();
    let (want, parts) = (all(&mut db), d.parts());
    drop(db);
    assert!(parts.iter().map(|p| d.at("data.parts").join(p).metadata().unwrap().len()).sum::<u64>() > 64 << 20, "too little to be past comparing");
    let (made, harmed) = (d.at("data.base.making"), Arc::new(AtomicU64::new(0)));
    let h = harmed.clone();
    on_cut(Some(Box::new(move |step| {
        if step == 11 {
            // In a row, and not where a block is only filled up.
            let mut b = std::fs::read(&made)?;
            let i = b.windows(11).position(|w| w == b"plain words").expect("a row");
            b[i] ^= 1;
            std::fs::write(&made, b)?;
            h.fetch_add(1, SeqCst);
        }
        Ok(())
    })));
    let r = fold(&d.at("data"), &look);
    on_cut(None);
    assert!(harmed.load(SeqCst) > 0);
    assert!(r.is_err(), "a harmed base is in use: {r:?}");
    assert_eq!(d.parts(), parts);
    assert!(!d.at("data.base").exists());
    fold(&d.at("data"), &look).unwrap().unwrap();
    holds(&d, &look, &want, "made again");
}

/// A page file put back from earlier, or one the disk brought back: no base
/// is made of it that is older than the one there is.
#[test]
fn a_base_is_never_replaced_by_an_older_one() {
    for look in both() {
        let d = Dir::new("no-older");
        let mut db = open(&d, &look);
        start(&mut db);
        (0..2).for_each(|r| round(&mut db, r));
        let old = std::fs::read(d.at("data.pages")).unwrap();
        let mut now = Vec::new();
        for r in 2..5 {
            round(&mut db, r);
            if r == 3 {
                fold(&d.at("data"), &look).unwrap().unwrap();
                now = std::fs::read(d.at("data.base")).unwrap();
            }
        }
        let want = all(&mut db);
        drop(db);
        assert!(!d.parts().is_empty());
        std::fs::write(d.at("data.pages"), &old).unwrap();
        assert_eq!(fold(&d.at("data"), &look).unwrap(), None);
        assert!(std::fs::read(d.at("data.base")).unwrap() == now, "an older base took its place");
        holds(&d, &look, &want, "with an older page file");
    }
}

/// Parts go oldest first, so that what is left whenever it stops is one
/// stretch of history up to now.
#[test]
fn whatever_stops_the_deleting_no_gap_is_left() {
    let look = Look(None);
    let d = Dir::new("no-gap");
    let mut db = open(&d, &look);
    start(&mut db);
    (0..6).for_each(|r| round(&mut db, r));
    let had = d.parts();
    let (seen, folder) = (Arc::new(Mutex::new(Vec::new())), d.at("data.parts"));
    let log = seen.clone();
    on_cut(Some(Box::new(move |step| {
        if step == 15 {
            let mut v: Vec<String> = std::fs::read_dir(&folder)?.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            v.sort();
            log.lock().unwrap().push(v);
        }
        Ok(())
    })));
    let f = fold(&d.at("data"), &look).unwrap().unwrap();
    on_cut(None);
    let seen = seen.lock().unwrap();
    assert!(f.parts >= 3 && seen.len() as u64 == f.parts, "{f:?}");
    for (i, left) in seen.iter().enumerate() {
        assert_eq!(left[..], had[i..], "before the {i}th went");
    }
}

/// The page file in use is of an earlier place than the new base: the log
/// from there on stays, and a start uses that page file.
#[test]
fn the_log_the_page_file_in_use_needs_stays() {
    use beenga_engine::base::{make, settle};
    for look in both() {
        let d = Dir::new("in-use");
        let mut db = open(&d, &look);
        start(&mut db);
        (0..3).for_each(|r| round(&mut db, r));
        let old = std::fs::read(d.at("data.pages")).unwrap();
        (3..6).for_each(|r| round(&mut db, r));
        let want = all(&mut db);
        drop(db);
        assert!(make(&d.at("data"), &d.at("data.pages"), &look).unwrap());
        std::fs::write(d.at("data.pages"), &old).unwrap();
        assert!(settle(&d.at("data"), &d.at("data.pages"), &look).unwrap().parts > 0);
        let c = Dir::new("in-use-started");
        copy(&d.0, &c.0);
        let mut db = open(&c, &look);
        assert!(db.page_note().is_none(), "the page file in use was no use: {:?}", db.page_note());
        assert_eq!(all(&mut db), want);
        holds(&d, &look, &want, "in use");
    }
}

/// What is there to do, at the two edges a server would go round and round
/// at: history no larger than the rows, and a base that is as new as the
/// last checkpoint while parts it stands for are still there.
#[test]
fn a_base_is_due_only_where_one_would_help() {
    let look = Look(None);
    let d = Dir::new("due");
    let mut db = open(&d, &look);
    start(&mut db);
    for i in 0..400 {
        db.execute(&format!("INSERT INTO a (n, c) VALUES ({i}, '{}')", "r".repeat(390))).unwrap();
    }
    db.checkpoint().unwrap();
    fold(&d.at("data"), &look).unwrap().unwrap();
    let size = |p: PathBuf| std::fs::metadata(p).map_or(0, |m| m.len());
    let older = || std::fs::read_dir(d.at("data.parts")).map_or(0, |l| l.map(|e| e.unwrap().metadata().unwrap().len()).sum::<u64>());
    let rows = || size(d.at("data.pages")).max(size(d.at("data.base")));
    let is = || due(&d.at("data"), &d.at("data.pages"), 0, &look).unwrap();
    let change = |db: &mut Db, id: u64, n: u64| (0..n).for_each(|i| drop(db.execute(&format!("UPDATE a SET c = '{}' WHERE id = {id}", char::from(b'a' + (i % 26) as u8).to_string().repeat(390))).unwrap()));
    change(&mut db, 1, 100);
    // History in older parts, but less of it than there are rows.
    db.checkpoint().unwrap();
    assert!(older() > 0 && older() <= rows(), "{} {}", older(), rows());
    while older() + size(d.at("data")) <= rows() {
        change(&mut db, 2, 50);
    }
    assert!(older() <= rows());
    assert_eq!(is(), Due::Checkpoint, "a base would do away with less than the rows take");
    // Stopped after the new base has its name, before any part went.
    change(&mut db, 3, 2000);
    db.checkpoint().unwrap();
    assert!(older() > rows());
    assert_eq!(is(), Due::Base);
    on_cut(Some(Box::new(|step| if step == 14 { Err(std::io::Error::other("stopped on purpose")) } else { Ok(()) })));
    let r = fold(&d.at("data"), &look);
    on_cut(None);
    assert!(r.is_err() && older() > rows());
    assert_eq!(is(), Due::Checkpoint, "a base of the same place would do nothing");
}

/// A block of rows lost on the way: what came is counted, whatever else
/// would find it.
#[test]
fn rows_lost_on_the_way_are_missed() {
    use beenga_engine::pages::{Opened, Sending, Taking};
    let look = Look(None);
    let d = Dir::new("short");
    let mut db = open(&d, &look);
    start(&mut db);
    (0..6).for_each(|r| round(&mut db, r));
    drop(db);
    let keys = look.pages().unwrap();
    let mut from = Sending::new(Opened::open(&d.at("data.pages"), &keys, 0, 0).unwrap());
    let mut pieces = Vec::new();
    while let Some(p) = from.next_piece().unwrap() {
        pieces.push(p);
    }
    let send = |without: Option<usize>| -> std::io::Result<bool> {
        let mut to = Taking::new(&d.at("came"), &keys)?;
        for (i, p) in pieces.iter().enumerate() {
            if Some(i) != without && to.take(p)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    };
    assert!(send(None).unwrap());
    // Those that hold rows, by the byte each piece begins with.
    let blocks: Vec<usize> = (0..pieces.len()).filter(|i| pieces[*i].windows(11).any(|w| w == b"plain words")).collect();
    assert!(!blocks.is_empty());
    for i in blocks {
        let e = send(Some(i)).expect_err("a piece is missing").to_string();
        assert!(e.contains("entries came"), "{e}");
    }
}
