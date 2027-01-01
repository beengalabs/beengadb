//! Backups: taken while the database is written to, opened again,
//! and put back.
#![cfg(unix)]

use beenga_engine::backup::{backup, check_backup, restore, Kept};
use beenga_engine::db::{Db, Paging};
use beenga_engine::base::{fold, Look};
use beenga_engine::log::{Disk, Medium};
use beenga_engine::{Flush, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("beenga-backup-{name}-{}-{}", std::process::id(), N.fetch_add(1, SeqCst)));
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
    Db::open_paged(Paging { every: 0, part, keys: reads(kb).pages().unwrap(), base: Some(d.join("data.base")), ..Paging::new(d.join("data.pages")) }, |h| medium(&log, kb, h)).map(|x| x.0).map_err(|e| e.to_string())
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

fn reads(kb: &Kb) -> Look {
    Look(kb.clone())
}

/// Plain and encrypted, with all of its history and with the older of it deleted.
fn each() -> Vec<(Kb, bool)> {
    both().into_iter().flat_map(|k| [(k.clone(), false), (k, true)]).collect()
}

/// A main database and two others beside it, each with its log cut a few
/// times. `old`: the older history is deleted, and there is some after it.
fn three(d: &Dir, kb: &Kb, old: bool) -> Vec<Vec<Vec<Value>>> {
    [String::new(), "data.databases/one".into(), "data.databases/two".into()]
        .iter()
        .enumerate()
        .map(|(n, at)| {
            let p = d.0.join(at);
            std::fs::create_dir_all(&p).unwrap();
            let mut db = open(&p, kb, 1);
            start(&mut db);
            for i in 1..=if old { 5 } else { 3 } {
                (0..4).for_each(|k| work(&mut db, i * 10 + k + n as u64 * 100));
                db.checkpoint().unwrap();
                if old && i == 3 {
                    assert!(fold(&p.join("data"), &reads(kb)).unwrap().unwrap().parts > 0);
                }
            }
            assert_eq!(p.join("data.base").exists(), old);
            work(&mut db, 70);
            all(&mut db)
        })
        .collect()
}

fn names(k: &[Kept]) -> Vec<&str> {
    k.iter().map(|k| k.name.as_deref().unwrap_or("-")).collect()
}

/// What is put back is what was there, in every database, and goes on being
/// one. Not over anything that is there already.
#[test]
fn what_is_put_back_is_what_was_there() {
    for (kb, old) in each() {
        let (d, b, r) = (Dir::new("from"), Dir::new("to"), Dir::new("back"));
        let want = three(&d, &kb, old);
        let made = backup(&d.data(), &b.0, &reads(&kb)).unwrap();
        assert_eq!(names(&made), ["-", "one", "two"]);
        assert_eq!(made[0].rows, (want[0].len() - 1) as u64, "rows of a and b, and one line of totals");
        assert_eq!(names(&check_backup(&b.0, &reads(&kb)).unwrap()), ["-", "one", "two"]);
        restore(&b.0, &r.data(), &reads(&kb)).unwrap();
        for (n, at) in ["", "data.databases/one", "data.databases/two"].iter().enumerate() {
            for (home, what) in [(&r, "put back"), (&d, "backed up")] {
                let mut db = open(&home.0.join(at), &kb, 1);
                assert_eq!(all(&mut db), want[n], "{what}: {at}");
            }
            let mut db = open(&r.0.join(at), &kb, 1);
            work(&mut db, 80);
            db.checkpoint().unwrap();
            let now = all(&mut db);
            drop(db);
            assert_eq!(all(&mut open(&r.0.join(at), &kb, 1)), now, "and goes on");
        }
        let before = files(&r.0);
        assert!(restore(&b.0, &r.data(), &reads(&kb)).is_err(), "over a database");
        assert!(files(&r.0) == before);
        for left in [".parts", ".base", ".pages", ".databases"] {
            let x = Dir::new("left");
            std::fs::create_dir_all(x.0.join(format!("data{left}"))).unwrap();
            assert!(restore(&b.0, &x.data(), &reads(&kb)).is_err(), "over {left}");
            assert!(!x.data().exists());
        }
    }
}

/// Taken again and again into one folder while clients commit and the log is
/// cut: each is whole, and has all that was called safe before it began. The
/// parts there already aren't copied again.
#[test]
fn a_backup_beside_writes_has_all_that_was_safe() {
    for kb in both() {
        let (d, b) = (Dir::new("live"), Dir::new("lives"));
        let mut db = open(&d.0, &kb, 30_000);
        let group = db.group_commit().unwrap();
        start(&mut db);
        db.execute(&format!("INSERT INTO a (n, c) VALUES {}", ["(0, 'z')"; 6].join(","))).unwrap();
        group.wait(group.written()).unwrap();
        let (db, stop, made) = (Mutex::new(db), AtomicBool::new(false), AtomicU64::new(0));
        // Every so many changes, by whoever makes them: a checkpoint, and so a cut now and then.
        let upto_next = |n: &AtomicU64| n.fetch_add(1, SeqCst) % 60 == 59;
        let safe: Vec<AtomicU64> = (0..6).map(|_| AtomicU64::new(0)).collect();
        std::thread::scope(|s| {
            for c in 0..6 {
                let (db, safe, group, stop, made, upto_next) = (&db, &safe, &group, &stop, &made, &upto_next);
                s.spawn(move || {
                    while !stop.load(SeqCst) {
                        let n = made;
                        let upto = {
                            let mut d = db.lock().unwrap();
                            d.execute(&format!("UPDATE a SET n = n + 1, c = '{}' WHERE id = {}", "k".repeat(200), c + 1)).unwrap();
                            if upto_next(n) {
                                d.checkpoint().unwrap();
                            }
                            group.written()
                        };
                        group.wait(upto).unwrap();
                        safe[c].fetch_add(1, SeqCst);
                    }
                });
            }
            let took = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (mut last, mut before) = (0, 0);
                for i in 0..12 {
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    // On a busy machine that may be too short for even one commit.
                    let t = std::time::Instant::now();
                    while safe.iter().map(|x| x.load(SeqCst)).sum::<u64>() <= before {
                        assert!(t.elapsed().as_secs() < 60, "nothing was committed for a minute");
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let had: Vec<u64> = safe.iter().map(|x| x.load(SeqCst)).collect();
                    let k = backup(&d.data(), &b.0, &reads(&kb)).unwrap().remove(0);
                    assert!(k.transactions > last, "nothing new");
                    last = k.transactions;
                    // Only what is safe after this is sure to be new to the next.
                    before = safe.iter().map(|x| x.load(SeqCst)).sum::<u64>() + safe.len() as u64;
                    // Not the space prepared after the log, a MB or more of zeros.
                    let part = std::fs::read(b.data()).unwrap();
                    assert!(part[part.len() - 65..].iter().any(|x| *x != 0), "it ends in zeros: {} bytes", part.len());
                    if i > 6 {
                        assert!(k.copied < k.bytes, "all of it was copied again: {} of {}", k.copied, k.bytes);
                    }
                    let r = Dir::new("then");
                    restore(&b.0, &r.data(), &reads(&kb)).unwrap();
                    let mut x = open(&r.0, &kb, 0);
                    for (i, n) in had.iter().enumerate() {
                        let got: u64 = x.execute(&format!("SELECT n FROM a WHERE id = {}", i + 1)).unwrap().rows()[0][0].to_string().parse().unwrap();
                        assert!(got >= *n, "row {}: {got}, and {n} were safe", i + 1);
                    }
                }
            }));
            stop.store(true, SeqCst);
            took.unwrap();
        });
        assert!(std::fs::read_dir(d.0.join("data.parts")).unwrap().count() > 3, "it was hardly cut");
    }
}

/// Any file of a backup that is damaged, short or gone is found, and nothing
/// is put back.
#[test]
fn a_damaged_backup_is_found_and_not_put_back() {
    for (kb, old) in each() {
        let (d, b) = (Dir::new("good"), Dir::new("bad"));
        three(&d, &kb, old);
        backup(&d.data(), &b.0, &reads(&kb)).unwrap();
        let all = files(&b.0);
        assert!(all.len() >= 13, "{} files", all.len());
        for (p, bytes) in &all {
            for harm in ["byte", "short", "gone", "empty"] {
                let mut x = bytes.clone();
                match harm {
                    // Near the start of a page: the ends of a base's are filled up with zeros.
                    "byte" if p.ends_with("data.base") => x[bytes.len() / 2 / 16384 * 16384 + 40] ^= 1,
                    "byte" => x[bytes.len() / 2] ^= 1,
                    "short" => x.truncate(bytes.len() / 2),
                    _ => x.clear(),
                }
                if harm == "gone" { std::fs::remove_file(p).unwrap() } else { std::fs::write(p, &x).unwrap() }
                let r = Dir::new("none");
                assert!(check_backup(&b.0, &reads(&kb)).is_err(), "{}, {harm}: it was called whole", p.display());
                assert!(restore(&b.0, &r.data(), &reads(&kb)).is_err(), "{}, {harm}: it was put back", p.display());
                assert!(files(&r.0).is_empty(), "{}, {harm}: something was made", p.display());
                std::fs::write(p, bytes).unwrap();
            }
        }
        // The list cut off after any whole line: a database would be left out.
        let list = std::fs::read_to_string(b.0.join("backup.txt")).unwrap();
        for (i, _) in list.match_indices('\n').filter(|(i, _)| i + 1 < list.len()) {
            std::fs::write(b.0.join("backup.txt"), &list[..=i]).unwrap();
            assert!(check_backup(&b.0, &reads(&kb)).is_err(), "a list of {} bytes was called whole", i + 1);
        }
        std::fs::write(b.0.join("backup.txt"), &list).unwrap();
        check_backup(&b.0, &reads(&kb)).unwrap();
    }
}

/// A database that is damaged, or another's, never takes the place of the
/// backup there is.
#[test]
fn a_good_backup_is_never_lost_to_a_bad_one() {
    for (kb, old) in each() {
        let (d, b, other) = (Dir::new("source"), Dir::new("kept"), Dir::new("other"));
        three(&d, &kb, old);
        backup(&d.data(), &b.0, &reads(&kb)).unwrap();
        let before = files(&b.0);
        let same = |what: &str| assert!(files(&b.0) == before, "{what}: the backup was changed");
        let mut db = open(&other.0, &kb, 1);
        start(&mut db);
        for i in 0..3 {
            (0..20).for_each(|k| work(&mut db, i * 20 + k + 5));
            db.checkpoint().unwrap();
        }
        drop(db);
        assert!(backup(&other.data(), &b.0, &reads(&kb)).is_err(), "another database's");
        same("another database's");
        for p in [d.data(), std::fs::read_dir(d.0.join("data.parts")).unwrap().next().unwrap().unwrap().path()] {
            let good = std::fs::read(&p).unwrap();
            let mut x = good.clone();
            x[good.len() / 2] ^= 1;
            std::fs::write(&p, x).unwrap();
            // More after it, or it would be an unfinished write.
            assert!(backup(&d.data(), &b.0, &reads(&kb)).is_err(), "a damaged {}", p.display());
            same("a damaged one");
            std::fs::write(&p, good).unwrap();
        }
        // Damaged only in what came since: what the backup has is all there.
        let changed = Dir::new("since");
        copy(&d.0, &changed.0);
        let mut db = open(&changed.0, &kb, 0);
        let had = std::fs::metadata(changed.data()).unwrap().len() as usize;
        (0..6).for_each(|k| work(&mut db, k + 400));
        drop(db);
        let mut x = std::fs::read(changed.data()).unwrap();
        assert!(x.len() > had + 1000);
        x[had + 200] ^= 1;
        std::fs::write(changed.data(), x).unwrap();
        assert!(backup(&changed.data(), &b.0, &reads(&kb)).is_err(), "damaged since");
        same("damaged since");
        // An earlier state of the same database: put back from an older copy, say.
        let earlier = Dir::new("earlier");
        copy(&d.0, &earlier.0);
        let mut db = open(&d.0, &kb, 1);
        (0..5).for_each(|k| work(&mut db, k + 200));
        drop(db);
        backup(&d.data(), &b.0, &reads(&kb)).unwrap();
        let before = files(&b.0);
        assert!(backup(&earlier.data(), &b.0, &reads(&kb)).is_err(), "an earlier state");
        assert!(files(&b.0) == before, "an earlier state changed it");
        // A folder with something else in it is left alone.
        let x = Dir::new("mine");
        std::fs::write(x.0.join("letter"), "dear").unwrap();
        assert!(backup(&d.data(), &x.0, &reads(&kb)).is_err());
        assert_eq!(files(&x.0).len(), 1);
    }
}

/// A database dropped, and another made under its name: the backup has the
/// new one, and the first one's copy is put aside, not written over. One that
/// was only dropped isn't put back.
#[test]
fn a_database_made_again_leaves_the_first_ones_copy() {
    for (kb, old) in each() {
        let (d, b, r) = (Dir::new("drop"), Dir::new("drops"), Dir::new("dropped"));
        three(&d, &kb, old);
        backup(&d.data(), &b.0, &reads(&kb)).unwrap();
        let first = files(&b.0.join("databases/one")).into_iter().map(|x| x.1).collect::<Vec<_>>();
        std::fs::remove_dir_all(d.0.join("data.databases/one")).unwrap();
        std::fs::remove_dir_all(d.0.join("data.databases/two")).unwrap();
        std::fs::create_dir_all(d.0.join("data.databases/one")).unwrap();
        let mut db = open(&d.0.join("data.databases/one"), &kb, 1);
        start(&mut db);
        work(&mut db, 7);
        let want = all(&mut db);
        drop(db);
        assert_eq!(names(&backup(&d.data(), &b.0, &reads(&kb)).unwrap()), ["-", "one"]);
        assert!(files(&b.0.join("databases-before/one.1")).into_iter().map(|x| x.1).collect::<Vec<_>>() == first, "the first one's copy");
        restore(&b.0, &r.data(), &reads(&kb)).unwrap();
        assert_eq!(all(&mut open(&r.0.join("data.databases/one"), &kb, 1)), want);
        assert!(!r.0.join("data.databases/two").exists(), "one that was dropped came back");
    }
}

/// A second backup stopped anywhere: the next one makes it whole, and if only
/// the list is old, what the list says is there and can be put back.
#[test]
fn a_backup_that_stopped_is_made_whole_by_the_next() {
    for (kb, old) in each() {
        let (d, one) = (Dir::new("stop"), Dir::new("first"));
        three(&d, &kb, old);
        backup(&d.data(), &one.0, &reads(&kb)).unwrap();
        let mut db = open(&d.0, &kb, 1);
        for i in 0..2 {
            (0..4).for_each(|k| work(&mut db, i * 10 + k + 300));
            db.checkpoint().unwrap();
        }
        let want = all(&mut db);
        drop(db);
        let two = Dir::new("second");
        copy(&one.0, &two.0);
        backup(&d.data(), &two.0, &reads(&kb)).unwrap();
        let had: Vec<PathBuf> = files(&one.0).into_iter().map(|x| x.0.strip_prefix(&one.0).unwrap().to_path_buf()).collect();
        let new: Vec<PathBuf> = files(&two.0).into_iter().map(|x| x.0.strip_prefix(&two.0).unwrap().to_path_buf()).filter(|p| !had.contains(p)).collect();
        assert_eq!(new.len(), 2, "{new:?}");
        for stopped in 0..5 {
            let c = Dir::new("stopped");
            copy(&one.0, &c.0);
            let half = |p: &str, of: &Path| std::fs::write(c.0.join(p), &std::fs::read(two.0.join(of)).unwrap()[..200]).unwrap();
            match stopped {
                0 => half("data.new", Path::new("data")),
                1 => {
                    std::fs::copy(two.0.join("data"), c.0.join("data.new")).unwrap();
                    half(&format!("{}.new", new[0].display()), &new[0]);
                }
                2 | 3 => new.iter().take(stopped - 1).for_each(|p| { std::fs::copy(two.0.join(p), c.0.join(p)).unwrap(); }),
                _ => {
                    new.iter().chain([&PathBuf::from("data")]).for_each(|p| { std::fs::copy(two.0.join(p), c.0.join(p)).unwrap(); });
                }
            }
            if ![2, 3].contains(&stopped) {
                check_backup(&c.0, &reads(&kb)).unwrap_or_else(|e| panic!("stopped {stopped}: {e}"));
            }
            backup(&d.data(), &c.0, &reads(&kb)).unwrap_or_else(|e| panic!("stopped {stopped}: {e}"));
            let r = Dir::new("whole");
            restore(&c.0, &r.data(), &reads(&kb)).unwrap();
            assert_eq!(all(&mut open(&r.0, &kb, 1)), want, "stopped {stopped}");
        }
    }
}

/// No one else can read a backup, or what is put back.
#[test]
fn only_its_owner_can_read_a_backup() {
    use std::os::unix::fs::PermissionsExt;
    let (d, b, r) = (Dir::new("mode"), Dir::new("modes"), Dir::new("mode-back"));
    three(&d, &None, true);
    let to = b.0.join("new");
    backup(&d.data(), &to, &reads(&None)).unwrap();
    restore(&to, &r.data(), &reads(&None)).unwrap();
    assert_eq!(std::fs::metadata(&to).unwrap().permissions().mode() & 0o077, 0);
    for (p, _) in files(&to).into_iter().chain(files(&r.0)) {
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o077, 0, "{}", p.display());
    }
}

// ---- One a day -----------------------------------------------------

use beenga_engine::backup::{dated, dated_there, forget_aside, stamp, stamped};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn day(n: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_798_500_000 + n * 86400)
}

#[test]
fn a_name_says_one_moment() {
    for s in [0, 59, 86399, 86400, 951_782_400, 1_709_164_800, 1_735_689_599, 4_102_444_799] {
        let t = UNIX_EPOCH + Duration::from_secs(s);
        assert_eq!(stamped(&stamp(t)), Some(t), "{}", stamp(t));
    }
    assert_eq!(stamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "20000229T000000Z");
    for no in ["", "lock", "20261228", "20261228T221757", "20261228T221757Zz", "20261228T221757Z.making", "20261328T221757Z", "20260229T000000Z", "20261228T241757Z", "20261228T226057Z", "+0261228T221757Z", "2026122éT22175Z", "20261228x221757Z", "19691231T235959Z"] {
        assert_eq!(stamped(no), None, "{no}");
    }
}

/// Each is whole by itself and gives the database as it was that day. Those
/// too old are deleted, with whatever was dropped or erased since, and
/// nothing else in the folder is touched.
#[test]
fn a_backup_a_day_and_the_old_ones_go() {
    for kb in both() {
        let (d, e) = (Dir::new("days"), Dir::new("kept"));
        let into = e.0.join("backups");
        let r = reads(&kb);
        std::fs::create_dir_all(d.0.join("data.databases/shop")).unwrap();
        let mut db = open(&d.0, &kb, 3000);
        let mut shop = open(&d.0.join("data.databases/shop"), &kb, 3000);
        start(&mut db);
        start(&mut shop);
        (0..20).for_each(|k| work(&mut shop, k));
        drop(shop);
        std::fs::create_dir_all(into.join("mine")).unwrap();
        std::fs::write(into.join("mine/notes"), "keep").unwrap();
        let mut then = Vec::new();
        let mut linked = 0;
        for n in 0..12 {
            for k in 0..15 {
                work(&mut db, n * 15 + k);
            }
            db.execute("CHECKPOINT").unwrap();
            if n == 4 {
                std::fs::remove_dir_all(d.0.join("data.databases/shop")).unwrap();
            }
            let (place, kept, gone) = dated(&d.data(), &into, 7, day(n), &r).unwrap();
            assert_eq!(kept.len(), if n < 4 { 2 } else { 1 });
            assert_eq!(gone.len(), usize::from(n >= 7), "day {n}: {gone:?}");
            then.push((place, all(&mut db)));
            linked += u64::from(kept[0].copied < kept[0].bytes / 2);
            let there: Vec<_> = dated_there(&into).unwrap().into_iter().map(|x| x.1).collect();
            assert_eq!(there, then[(n as usize).saturating_sub(6)..].iter().map(|x| x.0.clone()).collect::<Vec<_>>(), "day {n}");
            // Whatever was there before is gone for good with the last that had it.
            let shops = files(&into).iter().filter(|f| f.0.to_string_lossy().contains("shop")).count();
            assert_eq!(shops > 0, n <= 9, "day {n}");
        }
        assert!(linked > 5, "the older parts were copied every time ({linked})");
        assert_eq!(std::fs::read(into.join("mine/notes")).unwrap(), b"keep");
        for (i, (place, rows)) in then.iter().enumerate().skip(5) {
            // By itself: the others deleted.
            let alone = Dir::new("alone");
            copy(place, &alone.0.join("b"));
            restore(&alone.0.join("b"), &alone.data(), &r).unwrap();
            assert!(all(&mut open(&alone.0, &kb, 0)) == *rows, "day {i}");
        }
    }
}

/// One that fails deletes nothing, leaves nothing half made, and the next
/// goes on. A damaged earlier one isn't linked to.
#[test]
fn a_dated_backup_that_fails_costs_no_other() {
    for kb in both() {
        let (d, e) = (Dir::new("fails"), Dir::new("kept"));
        let r = reads(&kb);
        let mut db = open(&d.0, &kb, 3000);
        start(&mut db);
        for k in 0..40 {
            work(&mut db, k);
            if k % 13 == 12 {
                db.execute("CHECKPOINT").unwrap();
            }
        }
        let (first, ..) = dated(&d.data(), &e.0, 7, day(0), &r).unwrap();
        // Old by now, and the only good one: the database is damaged.
        let good = std::fs::read(d.data()).unwrap();
        let mut bad = good.clone();
        let mid = good.iter().rposition(|b| *b != 0).unwrap() / 2;
        bad[mid] ^= 1;
        std::fs::write(d.data(), &bad).unwrap();
        assert!(dated(&d.data(), &e.0, 7, day(30), &r).is_err());
        assert_eq!(dated_there(&e.0).unwrap().len(), 1);
        assert!(!e.0.join(format!("{}.making", stamp(day(30)))).exists());
        // Its last transaction damaged: opened, it is one short, and nothing else tells.
        let mut bad = good.clone();
        let end = good.iter().rposition(|b| *b != 0).unwrap();
        bad[end - 40] ^= 1;
        std::fs::write(d.data(), &bad).unwrap();
        let why = dated(&d.data(), &e.0, 7, day(30), &r).unwrap_err().to_string();
        assert!(why.contains("transactions, and the last backup"), "{why}");
        assert_eq!(dated_there(&e.0).unwrap().len(), 1);
        std::fs::write(d.data(), &good).unwrap();
        // The same second again, and two at once.
        assert!(dated(&d.data(), &e.0, 7, day(0), &r).is_err());
        let held = std::fs::File::open(e.0.join("lock")).unwrap();
        held.try_lock().unwrap();
        assert!(dated(&d.data(), &e.0, 7, day(1), &r).is_err_and(|e| e.to_string().contains("another backup")));
        held.unlock().unwrap();
        // One that stopped half way, and one half deleted.
        copy(&first, &e.0.join(format!("{}.making", stamp(day(2)))));
        copy(&first, &e.0.join(stamp(day(3))));
        std::fs::remove_file(e.0.join(stamp(day(3))).join("backup.txt")).unwrap();
        assert_eq!(dated_there(&e.0).unwrap().len(), 1);
        // The earlier backup's own part damaged since, its size the same.
        let part = files(&first).into_iter().find(|f| f.0.to_string_lossy().contains("data.parts")).expect("it was cut");
        let mut x = part.1.clone();
        let mid = x.len() / 2;
        x[mid] ^= 1;
        std::fs::write(&part.0, &x).unwrap();
        assert!(check_backup(&first, &r).is_err());
        let (second, kept, _) = dated(&d.data(), &e.0, 7, day(4), &r).unwrap();
        assert_eq!(check_backup(&second, &r).unwrap().len(), kept.len());
        assert_eq!(std::fs::read_dir(&e.0).unwrap().count(), 3, "the lock and two backups");
        // The clock put back: newer ones stay.
        dated(&d.data(), &e.0, 7, day(1), &r).unwrap();
        assert_eq!(dated_there(&e.0).unwrap().len(), 3);
    }
}

/// Dropped and made again it has fewer, and that is no damage.
#[test]
fn a_dated_backup_of_one_made_again() {
    for kb in both() {
        let (d, e) = (Dir::new("again"), Dir::new("kept"));
        let r = reads(&kb);
        let shop = d.0.join("data.databases/shop");
        let mut main = open(&d.0, &kb, 0);
        start(&mut main);
        for n in 0..3 {
            std::fs::create_dir_all(&shop).unwrap();
            let mut db = open(&shop, &kb, 0);
            for i in 0..5 - 2 * n {
                db.execute(&format!("CREATE TABLE t{i} (n INT)")).unwrap();
            }
            drop(db);
            let (_, kept, _) = dated(&d.data(), &e.0, 7, day(n), &r).unwrap();
            assert_eq!(kept[1].transactions, 5 - 2 * n);
            std::fs::remove_dir_all(&shop).unwrap();
        }
    }
}

/// One database alone, each of them, and what it says once it is put back in
/// the place of a later state: fewer transactions are no damage then, but are
/// again after the next backup.
#[test]
fn one_database_comes_out_of_a_backup() {
    use beenga_engine::backup::{bring, mark_put_back};
    for (kb, old) in each() {
        let (d, e, to) = (Dir::new("one"), Dir::new("kept"), Dir::new("to"));
        let was = three(&d, &kb, old);
        let r = reads(&kb);
        let (first, kept, _) = dated(&d.data(), &e.0, 9, day(0), &r).unwrap();
        for (n, name) in [None, Some("one"), Some("two")].into_iter().enumerate() {
            let p = to.0.join(n.to_string());
            assert_eq!(bring(&first, name, &p, &r).unwrap().rows, kept[n].rows);
            assert_eq!(all(&mut open(&p, &kb, 1)), was[n]);
            assert!(bring(&first, name, &p, &r).is_err(), "over what is there");
        }
        assert!(bring(&first, Some("three"), &to.0.join("x"), &r).is_err() && !to.0.join("x").exists());
        // Its last transaction damaged in the backup: it opens, one short. Only the list tells.
        let kept_one = first.join("databases/one/data");
        let whole = std::fs::read(&kept_one).unwrap();
        let mut bad = whole.clone();
        let end = whole.iter().rposition(|b| *b != 0).unwrap();
        bad[end - 40] ^= 1;
        std::fs::write(&kept_one, &bad).unwrap();
        let why = bring(&first, Some("one"), &to.0.join("short"), &r).unwrap_err().to_string();
        assert!(why.contains("this isn't what was backed up"), "{why}");
        assert!(!to.0.join("short").exists());
        std::fs::write(&kept_one, &whole).unwrap();
        // `one` goes on, is backed up, and is put back as it was before.
        let one = d.0.join("data.databases/one");
        (0..4).for_each(|k| work(&mut open(&one, &kb, 1), 200 + k));
        dated(&d.data(), &e.0, 9, day(1), &r).unwrap();
        std::fs::remove_dir_all(&one).unwrap();
        bring(&first, Some("one"), &one, &r).unwrap();
        if kb.is_some() {
            assert!(dated(&d.data(), &e.0, 9, day(3), &r).is_err(), "nothing says that it was put back");
        }
        mark_put_back(&one, day(2)).unwrap();
        let (_, now, _) = dated(&d.data(), &e.0, 9, day(3), &r).unwrap();
        assert_eq!((now[1].transactions, now[1].head), (kept[1].transactions, kept[1].head));
        // Its last transaction damaged after that: seen, as in any other.
        let whole = std::fs::read(one.join("data")).unwrap();
        let mut bad = whole.clone();
        let end = whole.iter().rposition(|b| *b != 0).unwrap();
        bad[end - 40] ^= 1;
        std::fs::write(one.join("data"), &bad).unwrap();
        if kb.is_some() {
            let why = dated(&d.data(), &e.0, 9, day(4), &r).unwrap_err().to_string();
            assert!(why.contains("transactions, and the last backup"), "{why}");
        }
    }
}

#[test]
fn what_was_put_aside_goes_after_a_while() {
    let d = Dir::new("aside");
    let old = stamp(day(0));
    let names = [format!("shop.{old}"), format!("shop.{old}.2"), format!("shop.{}", stamp(day(5))), "shop.1".into(), "shop".into(), old.clone()];
    for n in &names {
        std::fs::create_dir_all(d.0.join(n)).unwrap();
        std::fs::write(d.0.join(n).join("data"), "x").unwrap();
    }
    assert!(forget_aside(&d.0, 7, day(6)).unwrap().is_empty());
    let mut gone = forget_aside(&d.0, 7, day(7)).unwrap();
    gone.sort();
    assert_eq!(gone, names[..2]);
    assert_eq!(std::fs::read_dir(&d.0).unwrap().count(), 4);
    assert!(forget_aside(&d.0.join("none"), 7, day(7)).unwrap().is_empty());
}

/// Old history deleted in the middle of a backup: after the log was read, and
/// before it is copied. What is taken is whole all the same.
#[test]
fn history_deleted_in_the_middle_of_a_backup() {
    use beenga_engine::parts::on_cut;
    for (kb, old) in each() {
        for times in [1, 3, 9] {
            let (d, b) = (Dir::new("middle"), Dir::new("taken"));
            let want = three(&d, &kb, old);
            let (data, k, went) = (d.data(), kb.clone(), std::sync::Arc::new(AtomicU64::new(0)));
            let n = went.clone();
            on_cut(Some(Box::new(move |step| {
                if step == 21 && n.load(SeqCst) < times {
                    // Always something to delete: another cut first.
                    let (data, k) = (data.clone(), k.clone());
                    std::thread::spawn(move || {
                        let mut db = open(data.parent().unwrap(), &k, 1);
                        work(&mut db, 500);
                        db.checkpoint().unwrap();
                        drop(db);
                        assert!(fold(&data, &reads(&k)).unwrap().unwrap().parts > 0);
                    })
                    .join()
                    .unwrap();
                    n.fetch_add(1, SeqCst);
                }
                Ok(())
            })));
            let made = backup(&d.data(), &b.0, &reads(&kb));
            on_cut(None);
            assert!(went.load(SeqCst) > 0);
            if let Err(e) = &made {
                // Always another one: it gives up, and leaves no list that says there is a backup.
                assert_eq!(times, 9, "{e}");
                assert!(check_backup(&b.0, &reads(&kb)).is_err());
                continue;
            }
            check_backup(&b.0, &reads(&kb)).unwrap();
            let r = Dir::new("back");
            restore(&b.0, &r.data(), &reads(&kb)).unwrap();
            let got = all(&mut open(&r.0, &kb, 1));
            assert!(got.len() >= want[0].len());
            assert_eq!(all(&mut open(&r.0.join("data.databases/two"), &kb, 1)), want[2]);
        }
    }
}

/// A backup from before the history was deleted can't go on into the same
/// folder: it says so and stays. Dated ones go on, and share the base.
#[test]
fn backups_before_and_after_history_was_deleted() {
    use std::os::unix::fs::MetadataExt;
    for kb in both() {
        let (d, b, e) = (Dir::new("history"), Dir::new("same"), Dir::new("kept"));
        three(&d, &kb, false);
        let r = reads(&kb);
        backup(&d.data(), &b.0, &r).unwrap();
        let first = dated(&d.data(), &e.0, 9, day(0), &r).unwrap();
        assert!(std::fs::read_to_string(first.0.join("backup.txt")).unwrap().starts_with("BeengaDB backup 1\n"));
        let more = |i: u64| {
            let mut db = open(&d.0, &kb, 1);
            (0..3).for_each(|k| work(&mut db, i + k));
            db.checkpoint().unwrap();
            all(&mut db)
        };
        (0..4).for_each(|i| drop(more(560 + i * 10)));
        fold(&d.data(), &r).unwrap().unwrap();
        let before = files(&b.0);
        let why = backup(&d.data(), &b.0, &r).unwrap_err().to_string();
        assert!(why.contains("give a new folder"), "{why}");
        assert!(files(&b.0) == before);
        let second = dated(&d.data(), &e.0, 9, day(1), &r).unwrap();
        // An engine from before must not take it for a backup it can read.
        assert!(std::fs::read_to_string(second.0.join("backup.txt")).unwrap().starts_with("BeengaDB backup 2\n"));
        let want = more(620);
        let third = dated(&d.data(), &e.0, 9, day(2), &r).unwrap();
        let ino = |p: &Path| std::fs::metadata(p.join("data.base")).unwrap().ino();
        assert_eq!(ino(&second.0), ino(&third.0), "the base was copied again");
        assert_ne!(ino(&third.0), ino(&d.0), "a backup shares a file with the database");
        for (x, rows) in [(&first, None), (&second, None), (&third, Some(&want))] {
            check_backup(&x.0, &r).unwrap();
            let to = Dir::new("each");
            restore(&x.0, &to.data(), &r).unwrap();
            let mut db = open(&to.0, &kb, 1);
            assert_eq!(db.head().unwrap().0, x.1[0].transactions);
            if let Some(w) = rows {
                assert_eq!(&all(&mut db), w);
            }
        }
        // A new base since: another file, and the old backups keep theirs.
        more(630);
        fold(&d.data(), &r).unwrap().unwrap();
        let fourth = dated(&d.data(), &e.0, 9, day(3), &r).unwrap();
        assert_ne!(ino(&third.0), ino(&fourth.0));
        [&second, &third, &fourth].iter().for_each(|x| drop(check_backup(&x.0, &r).unwrap()));
    }
}
