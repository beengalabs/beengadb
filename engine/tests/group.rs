//! Group commit: commits write under the database's lock and wait outside
//! it for a sync; one sync covers every commit written by then.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Flush, Group, Medium};
use beenga_engine::{Db, Output};
use std::sync::{Arc, Mutex};

fn temp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("beenga-group-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// What the server does for one statement: run it under the lock, note how
/// far the log is written, let go, wait for the sync.
fn commit(db: &Mutex<Db>, g: &Group, sql: &str) {
    let upto = {
        let mut d = db.lock().unwrap();
        d.execute(sql).unwrap();
        g.written()
    };
    g.wait(upto).unwrap();
}

#[test]
fn commits_arriving_together_share_syncs_and_all_last() {
    let dir = temp("share");
    let path = dir.join("data");
    let (mut d, _) = Db::open(&path, Flush::Drive).unwrap();
    let g = d.group_commit().expect("a file that syncs has a group");
    let t0 = std::time::Instant::now();
    d.execute("CREATE TABLE t (who INT, n INT)").unwrap();
    let db = Arc::new(Mutex::new(d));
    let (threads, each) = (16, 12);
    let hs: Vec<_> = (0..threads)
        .map(|w| {
            let (db, g) = (Arc::clone(&db), Arc::clone(&g));
            std::thread::spawn(move || {
                for i in 0..each {
                    commit(&db, &g, &format!("INSERT INTO t (who, n) VALUES ({w}, {i})"));
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let syncs = g.syncs.load(std::sync::atomic::Ordering::Relaxed);
    // Syncs to the drive take milliseconds, so commits pile up behind each.
    eprintln!("{syncs} syncs for {} commits in {:?}", threads * each, t0.elapsed());
    assert!(syncs < threads * each, "{syncs} syncs for {} commits: none shared", threads * each);
    assert!(syncs > 0);
    // Everything waited for is in the file: a fresh open finds it all.
    drop(db);
    let (mut again, _) = Db::open(&path, Flush::System).unwrap();
    match again.execute("SELECT COUNT(*) FROM t").unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows[0][0].to_string(), (threads * each).to_string()),
        o => panic!("{o:?}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_wait_returns_only_once_its_bytes_are_synced() {
    let dir = temp("wait");
    let mut disk = Disk::open(&dir.join("f"), Flush::System).unwrap();
    let g = disk.group().unwrap();
    assert_eq!(g.written(), 0);
    disk.append(b"hello").unwrap();
    disk.append(b" world").unwrap();
    assert_eq!(g.written(), 11);
    assert_eq!(g.syncs.load(std::sync::atomic::Ordering::Relaxed), 0, "appends alone don't sync");
    g.wait(5).unwrap();
    assert_eq!(g.syncs.load(std::sync::atomic::Ordering::Relaxed), 1);
    // The sync covered everything written by then: no second one.
    g.wait(11).unwrap();
    assert_eq!(g.syncs.load(std::sync::atomic::Ordering::Relaxed), 1);
    disk.append(b"!").unwrap();
    disk.sync_now().unwrap();
    assert_eq!(g.syncs.load(std::sync::atomic::Ordering::Relaxed), 2);
    // Handed over isn't written: the file has the bytes only once a wait covers them.
    let mut never = Disk::open(&dir.join("n"), Flush::Never).unwrap();
    let gn = never.group().expect("a file that never syncs still shares its writes");
    never.append(b"abc").unwrap();
    assert_eq!(gn.written(), 3);
    assert_eq!(std::fs::read(dir.join("n")).unwrap(), b"", "an append with a group wrote under the caller");
    gn.wait(3).unwrap();
    assert_eq!(std::fs::read(dir.join("n")).unwrap(), b"abc");
    // Reading back, cutting and dropping each write what is handed over first.
    never.append(b"def").unwrap();
    assert_eq!(never.read_all().unwrap(), b"abcdef");
    never.append(b"ghi").unwrap();
    never.truncate(4).unwrap();
    assert_eq!(std::fs::read(dir.join("n")).unwrap(), b"abcd");
    assert_eq!(gn.written(), 4);
    never.append(b"xyz").unwrap();
    drop(never);
    assert_eq!(std::fs::read(dir.join("n")).unwrap(), b"abcdxyz", "a file dropped with entries handed over lost them");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_checkpoint_syncs_the_log_before_it_writes_pages() {
    let dir = temp("pages");
    let path = dir.join("data");
    let paging = Paging::new(dir.join("data.pages"));
    let open = |paging: Paging| {
        let p = path.clone();
        Db::open_paged(paging, move |_| Ok(Box::new(Disk::open(&p, Flush::System)?) as Box<dyn Medium + Send>)).unwrap().0
    };
    let mut d = open(paging.clone());
    let g = d.group_commit().unwrap();
    d.execute_all("CREATE TABLE t (n INT); INSERT INTO t (n) VALUES (1), (2), (3)").unwrap();
    let before = g.syncs.load(std::sync::atomic::Ordering::Relaxed);
    d.execute("CHECKPOINT").unwrap();
    assert!(g.syncs.load(std::sync::atomic::Ordering::Relaxed) > before, "the checkpoint didn't sync the log");
    d.execute("INSERT INTO t (n) VALUES (4)").unwrap();
    g.wait(g.written()).unwrap();
    drop(d);
    let mut again = open(paging);
    match again.execute("SELECT SUM(n) FROM t").unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows[0][0].to_string(), "10"),
        o => panic!("{o:?}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An encrypted log passes group commit through to the file under it: a
/// sync it is asked for reaches the disk (found missing by a deliberate break).
#[cfg(feature = "crypto")]
#[test]
fn an_encrypted_log_passes_syncs_on() {
    use beenga_engine::sealed::{Keys, Sealed};
    let dir = temp("sealed");
    let keys = Keys::generate().unwrap();
    let mut s = Sealed::open_or_create(Disk::open(&dir.join("data"), Flush::System).unwrap(), &keys).unwrap();
    let g = s.group().expect("an encrypted log on a file that syncs has a group");
    s.append(b"one entry").unwrap();
    let before = g.syncs.load(std::sync::atomic::Ordering::Relaxed);
    s.sync_now().unwrap();
    assert!(g.syncs.load(std::sync::atomic::Ordering::Relaxed) > before, "sync_now didn't reach the file");
    assert!(g.written() > 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With a group, a commit is only queued: its hash, its seal and the write
/// come later, from whoever writes next. The log ends the same: the same
/// transactions, each hash after the one before, and `written` says exactly
/// how long the file is, so a wait covers what it says.
#[test]
fn queued_commits_make_the_log_they_would_have_made() {
    let dir = temp("queue");
    #[allow(unused_mut)]
    let mut kinds: Vec<(&str, Box<dyn Fn(&std::path::Path) -> Box<dyn Medium + Send>>)> = vec![("plain", Box::new(|p| Box::new(Disk::open(p, Flush::Never).unwrap()) as Box<dyn Medium + Send>))];
    #[cfg(feature = "crypto")]
    {
        use beenga_engine::sealed::{Keys, Sealed};
        let keys = Keys::generate().unwrap();
        kinds.push(("sealed", Box::new(move |p| Box::new(Sealed::open_or_create(Disk::open(p, Flush::Never).unwrap(), &keys).unwrap()) as Box<dyn Medium + Send>)));
    }
    for (kind, open) in &kinds {
        let (a, b) = (dir.join(format!("{kind}-each")), dir.join(format!("{kind}-queued")));
        let (mut each, mut queued) = (Db::open_on(open(&a)).unwrap().0, Db::open_on(open(&b)).unwrap().0);
        let g = queued.group_commit().unwrap();
        let size = || std::fs::metadata(&b).unwrap().len();
        let run = |each: &mut Db, queued: &mut Db, sql: &str| {
            each.execute(sql).unwrap();
            queued.execute(sql).unwrap();
        };
        run(&mut each, &mut queued, "CREATE TABLE t (n INT, w TEXT)");
        let start = size();
        for i in 0..20 {
            run(&mut each, &mut queued, &format!("INSERT INTO t (n, w) VALUES ({i}, '{}')", "w".repeat(i * 13)));
        }
        assert_eq!(size(), start, "{kind}: a commit wrote under the database's lock");
        g.wait(g.written()).unwrap();
        assert_eq!(size(), g.written(), "{kind}: written isn't where the file ends");
        run(&mut each, &mut queued, "UPDATE t SET n = n + 1 WHERE id = 3");
        assert!(size() < g.written());
        // Asking for the head brings the queue into it.
        assert_eq!(each.head(), queued.head(), "{kind}");
        run(&mut each, &mut queued, "DELETE FROM t WHERE id = 4");
        // Dropped with one queued and never waited for.
        drop((each, queued));
        assert_eq!(size(), g.written(), "{kind}: what was queued is lost when the database closes");
        if *kind == "plain" {
            // The same but for one bit, twice, in each frame written with others.
            let (x, y) = (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
            assert_eq!(x.len(), y.len());
            let apart: Vec<u8> = x.iter().zip(&y).filter(|(a, b)| a != b).map(|(a, b)| a ^ b).collect();
            assert_eq!(apart, [0x80; 42], "the 20 INSERTs went with the CREATE, the DELETE with the UPDATE");
        }
        let (x, y) = (Db::open_on(open(&a)).unwrap().0, Db::open_on(open(&b)).unwrap().0);
        assert_eq!(x.head(), y.head(), "{kind}");
        // Taken out of the database with some queued.
        let mut y = y;
        y.group_commit().unwrap();
        y.execute("DELETE FROM t WHERE id = 5").unwrap();
        let h = y.head();
        y.execute("DELETE FROM t WHERE id = 6").unwrap();
        let back = Db::open_on(y.into_medium().unwrap()).unwrap().0;
        assert_eq!(back.head().unwrap().0, h.unwrap().0 + 1, "{kind}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Commits, waits, heads, checkpoints and the end of the database, all at
/// once on many threads: no one waits for ever, and everything is there.
#[test]
fn waits_settling_and_checkpoints_cross_without_stopping() {
    let dir = temp("cross");
    let path = dir.join("data");
    let open = || {
        let p = path.clone();
        Db::open_paged(Paging::new(dir.join("data.pages")), move |_| Ok(Box::new(Disk::open(&p, Flush::Never)?) as Box<dyn Medium + Send>)).unwrap().0
    };
    for round in 0..15 {
        let mut d = open();
        let g = d.group_commit().unwrap();
        if round == 0 {
            d.execute("CREATE TABLE t (n INT)").unwrap();
        }
        let db = Arc::new(Mutex::new(d));
        let hs: Vec<_> = (0..8)
            .map(|w| {
                let (db, g) = (db.clone(), g.clone());
                std::thread::spawn(move || {
                    for i in 0..40 {
                        match (w, i % 8) {
                            (0, 3) => drop(db.lock().unwrap().execute("CHECKPOINT").unwrap()),
                            (1, _) => drop(db.lock().unwrap().head()),
                            _ => commit(&db, &g, "INSERT INTO t (n) VALUES (1)"),
                        }
                    }
                    // The last thread to go closes the database, others still waiting on the group.
                    let upto = g.written();
                    drop(db);
                    g.wait(upto).unwrap();
                })
            })
            .collect();
        drop(db);
        let t0 = std::time::Instant::now();
        while hs.iter().any(|h| !h.is_finished()) {
            assert!(t0.elapsed().as_secs() < 30, "a wait never returned");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), g.written());
        let mut again = open();
        let n = again.execute("SELECT COUNT(*) FROM t").unwrap().rows()[0][0].to_string();
        assert_eq!(n, ((round + 1) * (35 + 6 * 40)).to_string());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Too large for one entry: refused at once, as before, and the change is undone.
/// And if the log can't be written, whoever waits hears it, then and after.
#[test]
fn a_log_that_cannot_be_written_is_heard_by_all_who_wait() {
    struct Bad(Disk, Arc<std::sync::atomic::AtomicBool>);
    impl Medium for Bad {
        fn read_all(&mut self) -> std::io::Result<Vec<u8>> {
            self.0.read_all()
        }
        fn append(&mut self, b: &[u8]) -> std::io::Result<()> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("sealing failed on purpose"));
            }
            self.0.append(b)
        }
        fn truncate(&mut self, n: u64) -> std::io::Result<()> {
            self.0.truncate(n)
        }
        fn group(&mut self) -> Option<Arc<Group>> {
            self.0.group()
        }
    }
    let dir = temp("bad");
    let bad = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut d = Db::open_on(Box::new(Bad(Disk::open(&dir.join("d"), Flush::Never).unwrap(), bad.clone()))).unwrap().0;
    let g = d.group_commit().unwrap();
    d.execute("CREATE TABLE t (n INT)").unwrap();
    g.wait(g.written()).unwrap();
    bad.store(true, std::sync::atomic::Ordering::SeqCst);
    d.execute("INSERT INTO t (n) VALUES (1)").unwrap();
    let first = g.written();
    assert!(g.wait(first).is_err());
    bad.store(false, std::sync::atomic::Ordering::SeqCst);
    d.execute("INSERT INTO t (n) VALUES (2)").unwrap();
    assert!(g.wait(g.written()).is_err() && g.wait(first).is_err(), "one entry was lost, so nothing after it can be promised");
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}

type Open = Box<dyn Fn(&std::path::Path) -> Result<Db, String>>;

/// A plain log and, with `crypto`, a sealed one, each opened from a file that syncs.
fn kinds() -> Vec<(&'static str, Open)> {
    #[allow(unused_mut)]
    let mut kinds: Vec<(&'static str, Open)> = vec![("plain", Box::new(|p| Db::open(p, Flush::System).map(|x| x.0).map_err(|e| e.to_string())))];
    #[cfg(feature = "crypto")]
    {
        use beenga_engine::sealed::{Keys, Sealed};
        let keys = Keys::generate().unwrap();
        kinds.push((
            "sealed",
            Box::new(move |p| {
                let s = Sealed::open_or_create(Disk::open(p, Flush::System).unwrap(), &keys).map_err(|e| e.to_string())?;
                Db::open_on(Box::new(s)).map(|x| x.0).map_err(|e| e.to_string())
            }),
        ));
    }
    kinds
}

fn numbers(db: &mut Db) -> Vec<i64> {
    db.execute("SELECT n FROM t ORDER BY id").unwrap().rows().iter().map(|r| r[0].to_string().parse().unwrap()).collect()
}

/// The power goes while several commits are written at once over the space
/// prepared: the disk keeps any of the write's sectors and loses the rest.
/// Every commit answered before is there, of the others the first few or
/// none, and the database opens and takes more. The same file with one of the
/// writes before damaged, whole sectors wiped among them, is refused.
#[test]
fn any_sectors_of_the_last_write_may_be_lost_and_no_others() {
    const SECTOR: usize = 512;
    let dir = temp("torn");
    for (kind, open) in kinds() {
        let (path, one) = (dir.join(kind), dir.join(format!("{kind}-one")));
        let mut db = open(&path).unwrap();
        let g = db.group_commit().unwrap();
        db.execute("CREATE TABLE t (n INT, w TEXT)").unwrap();
        g.wait(g.written()).unwrap();
        // Writes of 7 commits each, of every size from a few bytes to some sectors.
        let (mut n, mut ends) = (0, vec![g.written() as usize]);
        for _ in 0..6 {
            for _ in 0..7 {
                n += 1;
                db.execute(&format!("INSERT INTO t (n, w) VALUES ({n}, '{}')", "x".repeat((n * n * 37) % 1700))).unwrap();
            }
            g.wait(g.written()).unwrap();
            ends.push(g.written() as usize);
        }
        // The file as it stands when the power goes, with the space after the log.
        let whole = std::fs::read(&path).unwrap();
        let (safe, end) = (ends[5], ends[6]);
        assert!(whole.len() > end + 100_000 && whole[end..].iter().all(|b| *b == 0), "{kind}: no space was prepared");
        let kept = (n - 7) as i64;
        let check = |bytes: &[u8], what: &str| {
            std::fs::write(&one, bytes).unwrap();
            let mut db = open(&one).unwrap_or_else(|e| panic!("{kind}, {what}: {e}"));
            let got = numbers(&mut db);
            assert!(got.len() as i64 >= kept && got.iter().enumerate().all(|(i, x)| *x == i as i64 + 1), "{kind}, {what}: {got:?}");
            db.execute("INSERT INTO t (n, w) VALUES (99, 'after')").unwrap();
            drop(db);
            assert_eq!(numbers(&mut open(&one).unwrap()).len(), got.len() + 1, "{kind}, {what}: not after a second start");
            got.len() as i64 - kept
        };
        let (first, last) = (safe / SECTOR, (end - 1) / SECTOR);
        let lose = |lost: &dyn Fn(usize) -> bool| {
            let mut b = whole.clone();
            for s in (first..=last).filter(|s| lost(*s)) {
                b[(s * SECTOR).max(safe)..((s + 1) * SECTOR).min(end)].fill(0);
            }
            b
        };
        assert_eq!(check(&whole, "nothing lost"), 7);
        assert_eq!(check(&lose(&|_| true), "all lost"), 0);
        let (mut some, mut seed) = ([0; 8], 7u64);
        for s in first..=last {
            some[check(&lose(&|x| x == s), &format!("sector {s} lost")) as usize] += 1;
            some[check(&lose(&|x| x < s), &format!("those before {s} lost")) as usize] += 1;
            some[check(&lose(&|x| x >= s), &format!("{s} and on lost")) as usize] += 1;
        }
        for round in 0..150 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let bits = seed >> 20;
            some[check(&lose(&|x| bits >> (x - first) & 1 == 1), &format!("round {round}")) as usize] += 1;
        }
        eprintln!("{kind}: {} sectors in the last write; commits kept of its 7: {some:?}", last - first + 1);
        assert!(some[..7].iter().filter(|n| **n > 0).count() > 3, "the cases are all alike: {some:?}");

        // Damage to what was answered: found, and the file left as it is.
        let refused = |b: &[u8], what: &str| {
            std::fs::write(&one, b).unwrap();
            assert!(open(&one).is_err(), "{kind}: {what} was taken for an unfinished write");
            assert_eq!(std::fs::read(&one).unwrap(), b, "{kind}: a refused open changed the file");
        };
        let from = ends[0];
        for i in (from..ends[4]).step_by(41) {
            let mut b = whole.clone();
            b[i] ^= 0xff;
            refused(&b, &format!("byte {i} changed"));
        }
        for s in from / SECTOR + 1..ends[4] / SECTOR {
            let mut b = whole.clone();
            b[s * SECTOR..(s + 1) * SECTOR].fill(0);
            refused(&b, &format!("sector {s} wiped"));
            // Also with the last write torn.
            b[(first + 1) * SECTOR..(first + 2) * SECTOR].fill(0);
            refused(&b, &format!("sector {s} wiped, the last write torn"));
        }
        // In the last write too, if all of its sectors are there and more of it follows.
        for i in safe..safe + 60 {
            let mut b = whole.clone();
            b[i] ^= 0x80;
            refused(&b, &format!("byte {i} of the last write changed"));
        }
        // Even the write just before the last, byte by byte where it starts and ends.
        for i in (ends[4]..ends[4] + 60).chain(safe - 60..safe) {
            let mut b = whole.clone();
            b[i] ^= 0x80;
            refused(&b, &format!("byte {i} of the last write but one changed"));
        }
        drop(db);
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, end, "{kind}: the space wasn't cut off at the end");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Writes that run into the space while it is being filled, small and large,
/// past several fillings: no zero lands on the log.
#[test]
fn space_filled_ahead_never_lands_on_the_log() {
    let dir = temp("space");
    let path = dir.join("f");
    let mut disk = Disk::open(&path, Flush::System).unwrap();
    disk.append(b"start").unwrap();
    let g = disk.group().unwrap();
    let mut want = b"start".to_vec();
    let mut ahead = 0;
    for i in 0..400usize {
        let n = if i % 50 == 49 { 3 << 20 } else { 1 + (i * 7919) % 90_000 };
        let bytes = vec![(i % 255) as u8 + 1; n];
        disk.append(&bytes).unwrap();
        want.extend(&bytes);
        g.wait(g.written()).unwrap();
        ahead += usize::from(std::fs::metadata(&path).unwrap().len() > want.len() as u64);
        if i == 200 {
            // Cut back in the middle of it all, then on.
            want.truncate(want.len() - n);
            disk.truncate(want.len() as u64).unwrap();
            assert_eq!(g.written(), want.len() as u64);
            assert_eq!(std::fs::read(&path).unwrap(), want);
        }
    }
    assert!(ahead > 300, "space was ready for {ahead} of 400 writes");
    // Read back while open: the log alone.
    assert!(disk.read_all().unwrap() == want);
    assert!(disk.read_part(want.len() as u64 - 3, 100).unwrap() == want[want.len() - 3..]);
    assert!(disk.read_part(want.len() as u64 + 10, 100).unwrap().is_empty());
    drop(disk);
    assert!(std::fs::read(&path).unwrap() == want, "the file isn't the log alone once closed");
    std::fs::remove_dir_all(&dir).unwrap();
}
