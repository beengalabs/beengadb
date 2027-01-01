//! A second database that follows a first: what the log gives it,
//! and what it makes of it.
#![cfg(unix)]

use beenga_engine::db::{Db, Paging};
use beenga_engine::follow::Feed;
use beenga_engine::log::{Disk, Group, Medium};
use beenga_engine::{Flush, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("beenga-follow-{name}-{}-{}", std::process::id(), N.fetch_add(1, SeqCst)));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn data(&self) -> PathBuf {
        self.0.join("data")
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Every file's name and bytes.
fn files(d: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(d).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push((p.clone(), std::fs::read(&p).unwrap()));
        }
    }
    out.sort();
    out
}

/// A log's keys, if it is encrypted.
type Kb = Option<Vec<u8>>;

#[cfg(feature = "crypto")]
fn both() -> Vec<Kb> {
    vec![None, Some(beenga_engine::sealed::Keys::generate().unwrap().to_bytes())]
}
#[cfg(not(feature = "crypto"))]
fn both() -> Vec<Kb> {
    vec![None]
}

fn medium(log: &Path, kb: &Kb, hint: Option<&[u8]>) -> std::io::Result<Box<dyn Medium + Send>> {
    let disk = Disk::open(log, Flush::System)?;
    #[cfg(feature = "crypto")]
    if let Some(kb) = kb {
        use beenga_engine::sealed::{Keys, Sealed};
        let k = Keys::from_bytes(kb)?;
        return Ok(match hint {
            Some(h) => Box::new(Sealed::open_at(disk, &k, h)?),
            None => Box::new(Sealed::open_or_create(disk, &k)?),
        });
    }
    let _ = (kb, hint);
    Ok(Box::new(disk))
}

fn try_open(d: &Path, kb: &Kb, part: u64) -> Result<Db, String> {
    let log = d.join("data");
    Db::open_paged(Paging { every: 0, part, ..Paging::new(d.join("data.pages")) }, |h| medium(&log, kb, h)).map(|x| x.0).map_err(|e| e.to_string())
}
fn open(d: &Path, kb: &Kb, part: u64) -> Db {
    try_open(d, kb, part).unwrap()
}

fn all(db: &mut Db) -> Vec<Vec<Value>> {
    ["SELECT id, n, c FROM a ORDER BY id", "SELECT id, a_id, n FROM b ORDER BY id", "SELECT COUNT(*), SUM(n) FROM b"].iter().flat_map(|q| db.execute(q).unwrap().rows().to_vec()).collect()
}

fn start(db: &mut Db) {
    db.execute("CREATE TABLE a (n INT NOT NULL, c VARCHAR(4000) NOT NULL)").unwrap();
    db.execute("CREATE TABLE b IN a (n INT NOT NULL)").unwrap();
}

/// The `i`th piece of work: rows put in, changed and taken out, a rollback, and every row at once.
fn work(db: &mut Db, i: u64) {
    let long = "x".repeat(100 + (i * 37 % 250) as usize);
    let mut go = |s: String| drop(db.execute(&s).unwrap_or_else(|e| panic!("{s}: {e}")));
    go(format!("INSERT INTO a (n, c) VALUES ({i}, '{long}')"));
    go(format!("INSERT INTO b (a_id, n) SELECT MAX(id), {i} FROM a"));
    go(format!("UPDATE a SET n = n + {} WHERE id = {}", i % 7, 1 + i % 5));
    if i % 4 == 0 {
        go("BEGIN".into());
        go(format!("UPDATE b SET n = -{i}"));
        go((if i % 8 == 0 { "ROLLBACK" } else { "COMMIT" }).into());
    }
    if i % 9 == 0 {
        go(format!("DELETE FROM b WHERE id = {}", i / 2));
    }
}



/// The first database: open, with group commit.
fn first(d: &Path, kb: &Kb, cut: u64) -> (Db, Arc<Group>) {
    let mut db = open(d, kb, cut);
    let g = db.group_commit().unwrap();
    (db, g)
}

fn feed_from(db: &Db, g: &Group, to: &Db) -> Feed {
    let mut f = db.feed().unwrap();
    let (n, h) = to.head().unwrap();
    assert!(f.go_to(g.synced(), n, &h).unwrap(), "the second isn't on the first's way");
    f
}

/// Everything that is safe in the first, taken by the second, some at a time.
fn catch_up(f: &mut Feed, g: &Group, to: &mut Db, count: u64) -> u64 {
    let mut n = 0;
    loop {
        let b = f.next(g.synced(), count, 1 << 20).unwrap();
        if b.is_empty() {
            return n;
        }
        assert!(b.len() as u64 <= count);
        n += b.len() as u64;
        to.take_sent(&b, &f.at().1).unwrap();
    }
}

fn safe(g: &Group) {
    g.wait(g.written()).unwrap();
}

/// The second has the first's rows, totals and hash after every step, each
/// with a log of its own: other keys, cut elsewhere, closed and opened again.
#[test]
fn the_second_has_what_the_first_has() {
    for kb in both() {
        let other = both().pop().unwrap();
        let (d, e) = (Dir::new("a"), Dir::new("b"));
        let (mut a, mut g) = first(&d.0, &kb, 1);
        let mut b = open(&e.0, &other, 1);
        start(&mut a);
        for i in 0..12 {
            (0..5).for_each(|k| work(&mut a, i * 5 + k));
            match i {
                2 | 5 => drop(a.checkpoint().unwrap()),
                3 | 8 => drop(b.checkpoint().unwrap()),
                6 => {
                    drop(b);
                    b = open(&e.0, &other, 1);
                }
                7 => {
                    drop((a, g));
                    (a, g) = first(&d.0, &kb, 1);
                }
                9 => {
                    a.execute("ALTER TABLE a ADD COLUMN later BIGINT NOT NULL DEFAULT 7").unwrap();
                }
                10 => {
                    a.execute("UPDATE a SET later = later + 1").unwrap();
                }
                _ => {}
            }
            safe(&g);
            let mut f = feed_from(&a, &g, &b);
            assert!(catch_up(&mut f, &g, &mut b, [1, 3, 1000][i as usize % 3]) > 0);
            assert_eq!(a.head(), b.head(), "step {i}");
            assert_eq!(all(&mut a), all(&mut b), "step {i}");
        }
        drop(b);
        // From its log alone, and then as the first.
        std::fs::remove_file(e.0.join("data.pages")).unwrap();
        let mut b = open(&e.0, &other, 1);
        assert_eq!(all(&mut a), all(&mut b));
        for k in 0..5 {
            work(&mut a, 90 + k);
            work(&mut b, 90 + k);
        }
        assert_eq!(all(&mut a), all(&mut b), "taking writes of its own");
        assert_eq!(a.head(), b.head());
    }
}

/// Read while the first is written to and cut: every transaction comes once,
/// in order, and none before it is safe.
#[test]
fn it_is_sent_what_is_safe_while_others_write() {
    for kb in both() {
        let (d, e) = (Dir::new("live"), Dir::new("behind"));
        let (mut db, g) = first(&d.0, &kb, 20_000);
        start(&mut db);
        db.execute(&format!("INSERT INTO a (n, c) VALUES {}", ["(0, 'z')"; 6].join(","))).unwrap();
        safe(&g);
        // As a standby does: one sync for all that came together.
        let (mut b, own) = first(&e.0, &kb, 30_000);
        let mut f = feed_from(&db, &g, &b);
        let (db, stop, made) = (Mutex::new(db), AtomicBool::new(false), AtomicU64::new(0));
        let told: Vec<AtomicU64> = (0..6).map(|_| AtomicU64::new(0)).collect();
        std::thread::scope(|s| {
            for c in 0..6 {
                let (db, g, stop, made, told) = (&db, &g, &stop, &made, &told);
                s.spawn(move || {
                    while !stop.load(SeqCst) {
                        let upto = {
                            let mut d = db.lock().unwrap();
                            d.execute(&format!("UPDATE a SET n = n + 1, c = '{}' WHERE id = {}", "k".repeat(200), c + 1)).unwrap();
                            if made.fetch_add(1, SeqCst) % 80 == 79 {
                                d.checkpoint().unwrap();
                            }
                            g.written()
                        };
                        g.wait(upto).unwrap();
                        told[c].fetch_add(1, SeqCst);
                    }
                });
            }
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // For most of a second, and on a busy machine until there was
                // enough to cut.
                let from = std::time::Instant::now();
                let cut = || std::fs::read_dir(d.0.join("data.parts")).map_or(0, |l| l.count()) > 5;
                let mut n = 0;
                while n < 40 || !cut() && from.elapsed().as_secs() < 60 {
                    n += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    let had: Vec<u64> = told.iter().map(|t| t.load(SeqCst)).collect();
                    let upto = g.synced();
                    loop {
                        let x = f.next(upto, 50, 1 << 20).unwrap();
                        if x.is_empty() {
                            break;
                        }
                        b.take_sent(&x, &f.at().1).unwrap();
                        safe(&own);
                    }
                    for (i, n) in had.iter().enumerate() {
                        let got: u64 = b.execute(&format!("SELECT n FROM a WHERE id = {}", i + 1)).unwrap().rows()[0][0].to_string().parse().unwrap();
                        assert!(got >= *n, "row {}: {got}, and {n} were answered", i + 1);
                    }
                }
            }));
            stop.store(true, SeqCst);
            ran.unwrap();
        });
        let mut db = db.into_inner().unwrap();
        safe(&g);
        catch_up(&mut f, &g, &mut b, 1000);
        assert_eq!(db.head(), b.head());
        assert_eq!(all(&mut db), all(&mut b));
        assert!(std::fs::read_dir(d.0.join("data.parts")).unwrap().count() > 3, "the first was hardly cut");
        assert!(told.iter().map(|t| t.load(SeqCst)).sum::<u64>() > 200);
    }
}

/// What isn't synced isn't sent: a crash could take it from the first, and
/// the second would then have what the first never had.
#[test]
fn what_is_not_yet_safe_is_not_sent() {
    for kb in both() {
        let d = Dir::new("unsafe");
        let (mut a, g) = first(&d.0, &kb, 0);
        start(&mut a);
        safe(&g);
        let mut f = a.feed().unwrap();
        let had = f.next(g.synced(), 1000, 1 << 20).unwrap().len();
        assert!(had > 0);
        work(&mut a, 1);
        assert!(f.next(g.synced(), 1000, 1 << 20).unwrap().is_empty(), "sent before it was safe");
        safe(&g);
        assert_eq!(f.next(g.synced(), 1000, 1 << 20).unwrap().len(), a.head().unwrap().0 as usize - had);
    }
}

/// The first's log damaged on its disk, any one byte of it: what comes before
/// is sent, the damaged transaction and those after it never are, and it says so.
#[test]
fn a_damaged_log_is_not_sent() {
    for kb in both() {
        let d = Dir::new("damaged");
        let (mut a, g) = first(&d.0, &kb, 0);
        start(&mut a);
        (0..5).for_each(|k| work(&mut a, k));
        safe(&g);
        let every = a.feed().unwrap().next(g.synced(), 1000, 1 << 20).unwrap();
        assert_eq!(every.len() as u64, a.head().unwrap().0);
        let good = std::fs::read(d.data()).unwrap();
        // An encrypted file's header isn't read again: the key is in memory.
        let header = if kb.is_some() { good.len().min(1500) } else { 0 };
        let mut told = 0;
        for i in 0..g.synced() as usize {
            let mut bad = good.clone();
            bad[i] ^= 1 << (i % 8);
            std::fs::write(d.data(), &bad).unwrap();
            let (mut f, mut got) = (a.feed().unwrap(), Vec::new());
            let end = loop {
                match f.next(g.synced(), 1, 1 << 20) {
                    Ok(x) if x.is_empty() => break true,
                    Ok(x) => got.extend(x),
                    Err(_) => break false,
                }
            };
            assert!(every.starts_with(&got), "byte {i}: something else was sent");
            assert!(!end || got == every && i < header, "byte {i}: {} of {} sent, and not a word", got.len(), every.len());
            told += usize::from(!end);
        }
        assert!(told > 1000, "{told}");
        std::fs::write(d.data(), &good).unwrap();
    }
}

/// Another database, one ahead of the first, one that went its own way:
/// told so, and nothing sent. What comes out of order, twice, changed or cut
/// short isn't taken, and the second is as it was.
#[test]
fn what_does_not_follow_is_refused() {
    for kb in both() {
        let (d, e, o) = (Dir::new("one"), Dir::new("two"), Dir::new("else"));
        let (mut a, g) = first(&d.0, &kb, 1);
        start(&mut a);
        (0..9).for_each(|k| work(&mut a, k));
        safe(&g);
        let mut b = open(&e.0, &kb, 1);
        let mut f = feed_from(&a, &g, &b);
        let some = f.next(g.synced(), 4, 1 << 20).unwrap();
        b.take_sent(&some, &f.at().1).unwrap();
        let rest = f.next(g.synced(), 5, 1 << 20).unwrap();
        let head = f.at().1;
        assert!(some.len() == 4 && rest.len() == 5);
        let (was, rows, bytes) = (b.head(), all(&mut b), files(&e.0));
        let mut no = |what: &str, x: &[Vec<u8>], h: &[u8; 32]| {
            assert!(b.take_sent(x, h).is_err(), "{what} was taken");
            assert!(b.head() == was && all(&mut b) == rows && files(&e.0) == bytes, "{what}: it changed");
        };
        no("the last ones again", &some, &head);
        no("one left out", &rest[1..], &head);
        no("cut short", &rest[..3], &head);
        no("another hash", &rest, &[7; 32]);
        let mut x = rest.clone();
        x.swap(1, 2);
        no("out of order", &x, &head);
        for i in 0..rest.len() {
            let mut x = rest.clone();
            let at = x[i].len() / 2;
            x[i][at] ^= 1;
            no("one bit changed", &x, &head);
        }
        // Rightly chained, and nothing this database could have done: none of it, the good ones before it included.
        for bad in [vec![255u8; 9], rest[0][..rest[0].len() - 1].to_vec()] {
            let x = [rest[0].clone(), bad];
            let h = beenga_engine::follow::head_after(&was.unwrap().1, &x);
            no("one that can't be read", &x, &h);
        }
        b.execute("BEGIN").unwrap();
        b.execute("UPDATE a SET n = n + 1").unwrap();
        assert!(b.take_sent(&rest, &head).is_err(), "with a transaction open");
        b.execute("ROLLBACK").unwrap();
        b.take_sent(&rest, &head).unwrap();

        let at = |to: &Db| {
            let (n, h) = to.head().unwrap();
            a.feed().unwrap().go_to(g.synced(), n, &h).unwrap()
        };
        assert!(at(&b));
        work(&mut b, 50);
        assert!(!at(&b), "one that went its own way");
        (0..60).for_each(|k| work(&mut b, 100 + k));
        assert!(!at(&b), "one ahead");
        let mut other = open(&o.0, &kb, 1);
        assert!(at(&other), "an empty one follows any");
        start(&mut other);
        work(&mut other, 3);
        assert!(!at(&other), "another database");
    }
}

/// What a feed begins with is looked at before anything is given, also where
/// nothing comes after it: another file's bytes are no log.
#[test]
fn a_feed_of_something_else_is_no_feed() {
    use beenga_engine::follow::Tail;
    struct Bytes(Vec<u8>, usize);
    impl Tail for Bytes {
        fn at(&self) -> u64 {
            self.1 as u64
        }
        fn more(&mut self, upto: u64, most: u64) -> std::io::Result<Vec<u8>> {
            let to = (upto as usize).min(self.0.len()).min(self.1 + most as usize);
            let out = self.0[self.1..to].to_vec();
            self.1 = to;
            Ok(out)
        }
    }
    let d = Dir::new("else");
    let mut db = Db::open(&d.data(), Flush::System).unwrap().0;
    let empty = std::fs::read(d.data()).unwrap();
    start(&mut db);
    drop(db);
    let full = std::fs::read(d.data()).unwrap();
    for whole in [empty, full] {
        let n = whole.len() as u64;
        let given = |b: Vec<u8>| Feed::new(Box::new(Bytes(b, 0))).next(n, 100, 1 << 20);
        assert!(given(whole.clone()).is_ok());
        let mut bad = whole;
        bad[0] ^= 1;
        assert!(matches!(given(bad), Err(beenga_engine::log::LogError::NotALog)));
    }
}
