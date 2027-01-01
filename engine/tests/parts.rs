//! The log cut into parts: whatever was cut, and wherever that
//! stopped, the database is the one a log never cut would give.
#![cfg(unix)]

use beenga_engine::db::{Db, Paging};
use beenga_engine::log::{Disk, Medium};
use beenga_engine::parts::{on_cut, read_whole};
use beenga_engine::{Flush, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!("beenga-parts-{name}-{}-{}", std::process::id(), N.fetch_add(1, SeqCst)));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn data(&self) -> PathBuf {
        self.0.join("data")
    }
    /// The older parts, in order.
    fn older(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(self.0.join("data.parts")).map(|d| d.map(|e| e.unwrap().path()).collect()).unwrap_or_default();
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

/// Every file's name and bytes, but the page file's: opening may set that aside.
fn files(d: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(d).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(files(&p));
        } else if !p.to_string_lossy().contains("pages") {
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

/// The same work on a log cut again and again and on one never cut, both
/// opened again and again: with the page file, without it, and with group
/// commit on or off.
#[test]
fn a_log_cut_gives_the_same_database_as_one_never_cut() {
    for kb in both() {
        for group in [false, true] {
            let (cut, one) = (Dir::new("cut"), Dir::new("one"));
            let (mut a, mut b) = (open(&cut.0, &kb, 3000), open(&one.0, &kb, 0));
            start(&mut a);
            start(&mut b);
            for i in 1..=120 {
                if group {
                    a.group_commit();
                    b.group_commit();
                }
                work(&mut a, i);
                work(&mut b, i);
                if i % 7 == 0 {
                    a.checkpoint().unwrap();
                    b.checkpoint().unwrap();
                }
                if i % 11 == 0 {
                    drop((a, b));
                    if i % 22 == 0 {
                        std::fs::remove_file(cut.0.join("data.pages")).unwrap();
                        std::fs::remove_file(one.0.join("data.pages")).unwrap();
                    }
                    (a, b) = (open(&cut.0, &kb, 3000), open(&one.0, &kb, 0));
                    assert_eq!(a.replayed(), b.replayed(), "what was read");
                    assert_eq!(all(&mut a), all(&mut b), "after {i}");
                }
            }
            assert_eq!(all(&mut a), all(&mut b));
            drop((a, b));
            assert!(cut.older().len() > 5, "{} parts", cut.older().len());
            assert_eq!(one.older().len(), 0);
            // The whole log, byte for byte, where nothing in it is random.
            if kb.is_none() {
                assert!(read_whole(&cut.data()).unwrap() == std::fs::read(one.data()).unwrap(), "the logs differ");
            }
        }
    }
}

/// A crash at each step of a cut, the first of a log and a later one, with
/// what was written since and without. Nothing saved is lost; and the log can
/// be cut again after it.
#[test]
fn a_crash_at_any_step_of_a_cut_loses_nothing() {
    for kb in both() {
        for before in [0, 2] {
            let d = Dir::new("crash");
            let mut db = open(&d.0, &kb, 1);
            db.group_commit();
            start(&mut db);
            for i in 1..=before {
                work(&mut db, i);
                db.checkpoint().unwrap();
            }
            (10..30).for_each(|i| work(&mut db, i));
            let want = all(&mut db);
            let copies = Dir::new("copies");
            let (from, to, steps) = (d.0.clone(), copies.0.clone(), Arc::new(Mutex::new(Vec::new())));
            let s = steps.clone();
            on_cut(Some(Box::new(move |n| {
                copy(&from, &to.join(n.to_string()));
                s.lock().unwrap().push(n);
                Ok(())
            })));
            db.begin_checkpoint().map(drop).unwrap();
            on_cut(None);
            // After the cut, with the checkpoint not written.
            copy(&d.0, &copies.0.join("8"));
            assert_eq!(*steps.lock().unwrap(), [1, 2, 3, 4, 5, 6, 7]);
            for n in 1..=8 {
                for no_pages in [false, true] {
                    let c = Dir::new("then");
                    copy(&copies.0.join(n.to_string()), &c.0);
                    if no_pages {
                        let _ = std::fs::remove_file(c.0.join("data.pages"));
                    }
                    let mut x = open(&c.0, &kb, 1);
                    assert_eq!(all(&mut x), want, "step {n}, {before} cuts before");
                    work(&mut x, 50);
                    let want = all(&mut x);
                    x.checkpoint().unwrap();
                    assert_eq!(x.page_note(), None, "step {n}: it couldn't be cut again");
                    drop(x);
                    for _ in 0..2 {
                        assert_eq!(all(&mut open(&c.0, &kb, 1)), want, "step {n}: after it was cut again");
                        let _ = std::fs::remove_file(c.0.join("data.pages"));
                    }
                }
            }
        }
    }
}

/// The disk refuses each step in turn. Up to the change of names the log goes
/// on in the file it has. After it, which file a crash would leave can't be
/// said: nothing more is taken until the database is opened again.
#[test]
fn a_step_the_disk_refuses_loses_nothing() {
    for kb in both() {
        for group in [false, true] {
            for n in 1..=7 {
                let d = Dir::new("refuse");
                let mut db = open(&d.0, &kb, 1);
                if group {
                    db.group_commit();
                }
                start(&mut db);
                (1..20).for_each(|i| work(&mut db, i));
                on_cut(Some(Box::new(move |k| if k == n { Err(std::io::Error::other("no room")) } else { Ok(()) })));
                let _ = db.checkpoint();
                on_cut(None);
                assert!(db.page_note().is_some_and(|m| m.contains("no room")), "step {n}: not said");
                let want = all(&mut db);
                if n < 7 {
                    assert!(d.older().is_empty() && !d.0.join("data.new").exists(), "step {n}: something is left");
                    work(&mut db, 40);
                    let want = all(&mut db);
                    drop(db);
                    assert_eq!(all(&mut open(&d.0, &kb, 1)), want, "step {n}");
                    continue;
                }
                let r = db.execute("INSERT INTO a (n, c) VALUES (1, 'late')");
                let safe = if group { db.group_commit().unwrap().wait(u64::MAX).is_ok() } else { r.is_ok() };
                assert!(!safe, "a change was called safe");
                drop(db);
                assert_eq!(all(&mut open(&d.0, &kb, 1)), want, "step {n}");
            }
        }
    }
}

/// With a good page file no older part is needed, not even the last.
/// Without one, a log with a part missing, short, swapped or damaged is
/// refused, whichever part it is, and no part or name is changed.
#[test]
fn older_parts_are_needed_only_without_the_page_file() {
    for kb in both() {
        let d = Dir::new("older");
        let mut db = open(&d.0, &kb, 1);
        start(&mut db);
        for i in 1..=4 {
            (0..6).for_each(|k| work(&mut db, i * 10 + k));
            db.checkpoint().unwrap();
        }
        let saved = all(&mut db);
        work(&mut db, 90);
        let want = all(&mut db);
        drop(db);
        let parts = d.older();
        assert_eq!(parts.len(), 4);
        let moved = Dir::new("moved");
        copy(&d.0, &moved.0);
        std::fs::remove_dir_all(moved.0.join("data.parts")).unwrap();
        let mut db = open(&moved.0, &kb, 1);
        assert_eq!(all(&mut db), want, "without its older parts");
        work(&mut db, 91);
        let after = all(&mut db);
        db.checkpoint().unwrap();
        drop(db);
        assert_eq!(all(&mut open(&moved.0, &kb, 1)), after, "and cut again");

        type Harm = fn(&[PathBuf], usize);
        let harms: [(&str, Harm); 8] = [
            ("gone", |p, i| std::fs::remove_file(&p[i]).unwrap()),
            ("empty", |p, i| std::fs::write(&p[i], b"").unwrap()),
            ("short", |p, i| std::fs::OpenOptions::new().write(true).open(&p[i]).unwrap().set_len(std::fs::metadata(&p[i]).unwrap().len() / 2).unwrap()),
            // By one byte more than the next part has as well.
            ("a little short", |p, i| {
                let head = |p: &Path| (std::fs::read(p).unwrap(), |b: &[u8], at: usize| if b.starts_with(b"BEENGAP1") { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) } else { 0 });
                let newest = p[i].parent().unwrap().with_file_name("data");
                let ((next, at), (own, _)) = (head(p.get(i + 1).unwrap_or(&newest)), head(&p[i]));
                std::fs::write(&p[i], &own[..(at(&next, 8) - at(&own, 16) - 1) as usize]).unwrap();
            }),
            ("swapped", |p, i| {
                let j = (i + 1) % p.len();
                let (a, b) = (std::fs::read(&p[i]).unwrap(), std::fs::read(&p[j]).unwrap());
                std::fs::write(&p[i], b).unwrap();
                std::fs::write(&p[j], a).unwrap();
            }),
            ("a byte in the middle", |p, i| flip(&p[i], std::fs::metadata(&p[i]).unwrap().len() / 2)),
            ("a byte of the header", |p, i| flip(&p[i], 12)),
            ("a byte of the first bytes kept", |p, i| flip(&p[i], 30)),
        ];
        for (what, harm) in harms {
            for i in 0..parts.len() {
                let c = Dir::new("harm");
                copy(&d.0, &c.0);
                std::fs::remove_file(c.0.join("data.pages")).unwrap();
                harm(&c.older(), i);
                let before = files(&c.0);
                // An encrypted log's own header is in every part: the newest's is read.
                if i == 0 && kb.is_some() && what.contains("header") || i == 0 && kb.is_some() && what.contains("first bytes") {
                    assert_eq!(all(&mut open(&c.0, &kb, 1)), want, "part {i} {what}");
                    continue;
                }
                let e = try_open(&c.0, &kb, 1).err().unwrap_or_else(|| panic!("part {i} {what}: it opened"));
                // It says what is wrong, not only that the log doesn't hold together.
                let says = match what {
                    "gone" | "short" | "a little short" => "isn't here",
                    "swapped" => "this part starts at byte",
                    _ => "",
                };
                assert!(!e.is_empty() && e.contains(says), "part {i} {what}: {e}");
                assert!(files(&c.0) == before, "part {i} {what}: a file was changed ({e})");
            }
        }
        // The newest gone, and the older ones there: never a new database.
        let c = Dir::new("newest");
        copy(&d.0, &c.0);
        std::fs::remove_file(c.data()).unwrap();
        for _ in 0..2 {
            assert!(try_open(&c.0, &kb, 1).is_err(), "it opened without its newest part");
        }
        let _ = std::fs::remove_file(c.0.join("data.pages"));
        for _ in 0..2 {
            assert!(try_open(&c.0, &kb, 1).is_err(), "it opened without its newest part or its page file");
        }
        assert_ne!(saved, want);
    }
}

fn flip(p: &Path, at: u64) {
    let mut b = std::fs::read(p).unwrap();
    b[at as usize] ^= 0x40;
    std::fs::write(p, b).unwrap();
}

/// The end of the newest part torn off at every byte, and each sector of the
/// last write lost, after a cut: the same as in a log never cut.
#[test]
fn an_unfinished_write_after_a_cut_is_dropped() {
    for kb in both() {
        let d = Dir::new("torn");
        let mut db = open(&d.0, &kb, 1);
        start(&mut db);
        (1..12).for_each(|i| work(&mut db, i));
        db.checkpoint().unwrap();
        let mut states = vec![all(&mut db)];
        let mut ends = vec![std::fs::metadata(d.data()).unwrap().len()];
        for i in 1..=3 {
            db.execute(&format!("INSERT INTO a (n, c) VALUES ({i}, '{}')", "y".repeat(i * 700))).unwrap();
            states.push(all(&mut db));
            ends.push(std::fs::metadata(d.data()).unwrap().len());
        }
        drop(db);
        let whole = std::fs::read(d.data()).unwrap();
        let check = |bytes: &[u8], want: &Vec<Vec<Value>>, what: String| {
            let c = Dir::new("tear");
            copy(&d.0, &c.0);
            std::fs::write(c.data(), bytes).unwrap();
            let mut x = open(&c.0, &kb, 1);
            assert_eq!(all(&mut x), *want, "{what}");
            x.execute("INSERT INTO a (n, c) VALUES (9, 'on')").unwrap();
            let want = all(&mut x);
            drop(x);
            assert_eq!(all(&mut open(&c.0, &kb, 1)), want, "{what}, and on");
        };
        for at in (ends[0]..=ends[3]).step_by(97).chain(ends.iter().flat_map(|e| [e - 1, *e])).filter(|a| *a >= ends[0]) {
            check(&whole[..at as usize], &states[ends.iter().rposition(|e| *e <= at).unwrap()], format!("cut at {at}"));
        }
        for sector in ends[2] / 512 + 1..ends[3] / 512 {
            let mut b = whole.clone();
            b[sector as usize * 512..(sector as usize + 1) * 512].fill(0);
            check(&b, &states[2], format!("sector {sector} lost"));
        }
    }
}

/// Several commits written at once after a cut, and the disk lost a sector of
/// the first of them: an unfinished write, told from damage by where the
/// sectors lie in the file. All of them go, and nothing before.
#[test]
fn a_sector_lost_of_commits_written_together_after_a_cut() {
    for kb in both() {
        let d = Dir::new("sector");
        let mut db = open(&d.0, &kb, 1);
        let g = db.group_commit().unwrap();
        start(&mut db);
        (1..12).for_each(|i| work(&mut db, i));
        db.checkpoint().unwrap();
        db.execute("INSERT INTO a (n, c) VALUES (1, 'before')").unwrap();
        g.wait(g.written()).unwrap();
        let (want, from) = (all(&mut db), g.synced());
        for i in 0..3 {
            db.execute(&format!("INSERT INTO a (n, c) VALUES ({i}, '{}')", "y".repeat(3000))).unwrap();
        }
        g.wait(g.written()).unwrap();
        drop((db, g));
        let whole = std::fs::read(d.data()).unwrap();
        let shift = u64::from_le_bytes(whole[16..24].try_into().unwrap());
        assert_eq!(shift % 512, 0);
        let first = (from - shift) / 512 + 1;
        for sector in first..first + 4 {
            let c = Dir::new("lost");
            copy(&d.0, &c.0);
            let mut b = whole.clone();
            b[sector as usize * 512..(sector as usize + 1) * 512].fill(0);
            std::fs::write(c.data(), b).unwrap();
            assert_eq!(all(&mut open(&c.0, &kb, 1)), want, "sector {sector}");
        }
    }
}

/// Many commit while the log is cut again and again. What was said to be safe
/// is there after a crash at any moment since, page file or not.
#[test]
fn commits_go_on_beside_cuts() {
    for kb in both() {
        let d = Dir::new("beside");
        let mut db = open(&d.0, &kb, 1);
        let group = db.group_commit().unwrap();
        start(&mut db);
        db.execute(&format!("INSERT INTO a (n, c) VALUES {}", ["(0, 'z')"; 8].join(","))).unwrap();
        group.wait(group.written()).unwrap();
        let db = Mutex::new(db);
        let safe: Vec<AtomicU64> = (0..8).map(|_| AtomicU64::new(0)).collect();
        let (done, cuts, from) = (AtomicU64::new(0), AtomicU64::new(0), std::time::Instant::now());
        std::thread::scope(|s| {
            for c in 0..8 {
                let (db, safe, group, done, cuts) = (&db, &safe, &group, &done, &cuts);
                s.spawn(move || {
                    let mut n = 0;
                    // On until it was cut often enough, however the machine shares its time.
                    while n < 150 || (cuts.load(SeqCst) < 4 && from.elapsed().as_secs() < 60) {
                        n += 1;
                        let upto = {
                            let mut d = db.lock().unwrap();
                            d.execute(&format!("UPDATE a SET n = n + 1 WHERE id = {}", c + 1)).unwrap();
                            group.written()
                        };
                        group.wait(upto).unwrap();
                        safe[c].fetch_add(1, SeqCst);
                    }
                    done.fetch_add(1, SeqCst);
                });
            }
            while done.load(SeqCst) < 8 {
                let had: Vec<u64> = safe.iter().map(|x| x.load(SeqCst)).collect();
                // A crash now: with the database held, so that the copy is of one moment.
                let mut g = db.lock().unwrap();
                let c = Dir::new("then");
                copy(&d.0, &c.0);
                g.checkpoint().unwrap();
                cuts.store(d.older().len() as u64, SeqCst);
                assert_eq!(g.page_note(), None);
                drop(g);
                let mut x = open(&c.0, &kb, 1);
                for (i, n) in had.iter().enumerate() {
                    let got = x.execute(&format!("SELECT n FROM a WHERE id = {}", i + 1)).unwrap().rows()[0][0].to_string().parse::<u64>().unwrap();
                    assert!(got >= *n, "row {}: {got}, and {n} were safe", i + 1);
                }
            }
        });
        let mut db = db.into_inner().unwrap();
        let want = all(&mut db);
        drop(db);
        assert!(d.older().len() > 3, "{} parts", d.older().len());
        for _ in 0..2 {
            assert_eq!(all(&mut open(&d.0, &kb, 1)), want);
            let _ = std::fs::remove_file(d.0.join("data.pages"));
        }
    }
}

/// Any stretch of the log reads the same from its parts as from one file,
/// wherever it starts and ends, and its first bytes need no older part.
#[test]
fn any_stretch_reads_as_from_one_file() {
    let d = Dir::new("stretch");
    let mut db = open(&d.0, &None, 1);
    start(&mut db);
    for i in 1..=3 {
        (0..4).for_each(|k| work(&mut db, i * 10 + k));
        db.checkpoint().unwrap();
    }
    work(&mut db, 40);
    drop(db);
    let whole = read_whole(&d.data()).unwrap();
    let mut edges: Vec<usize> = d.older().iter().map(|p| p.file_name().unwrap().to_str().unwrap().parse().unwrap()).collect();
    let newest = std::fs::read(d.data()).unwrap();
    edges.push(u64::from_le_bytes(newest[8..16].try_into().unwrap()) as usize);
    edges.push(whole.len());
    let mut places: Vec<usize> = edges.iter().flat_map(|e| [e.saturating_sub(1), *e, e + 1, e + 31, e + 32, e + 700]).chain([15, 16, 17, 1254]).collect();
    places.sort();
    places.dedup();
    let mut disk = Disk::open(&d.data(), Flush::System).unwrap();
    for &at in &places {
        for &to in places.iter().filter(|t| **t >= at) {
            let want = &whole[at.min(whole.len())..to.min(whole.len())];
            assert!(disk.read_part(at as u64, to - at).unwrap() == want, "{at} to {to}");
        }
        assert!(disk.read_part(at as u64, usize::MAX).unwrap() == whole[at.min(whole.len())..], "{at} to the end");
    }
    std::fs::remove_dir_all(d.0.join("data.parts")).unwrap();
    assert_eq!(disk.head(1254).unwrap(), whole[..16]);
}

/// It is cut when its newest part holds enough, not the whole log.
#[test]
fn only_what_the_newest_part_holds_counts() {
    for kb in both() {
        for group in [false, true] {
            let d = Dir::new("counts");
            let mut db = open(&d.0, &kb, 20_000);
            if group {
                db.group_commit();
            }
            start(&mut db);
            let mut cuts = Vec::new();
            for i in 0..80 {
                db.execute(&format!("INSERT INTO a (n, c) VALUES ({i}, '{}')", "z".repeat(1000))).unwrap();
                db.checkpoint().unwrap();
                if d.older().len() > cuts.len() {
                    cuts.push(i);
                }
            }
            // About 1,050 bytes each: a cut at every nineteenth or so.
            assert!((3..=5).contains(&cuts.len()) && cuts.windows(2).all(|w| (16..=20).contains(&(w[1] - w[0]))), "cut after {cuts:?}");
        }
    }
}

/// An older file under the newest part's name: each older part in turn,
/// changed places with it, or copied over it, or a copy of the newest from
/// before its last commits. Opened, commits called safe would be gone without
/// a word. With the page file and without, and through what reads a copy.
#[test]
fn an_older_file_in_the_newest_place_is_refused() {
    for kb in both() {
        let d = Dir::new("place");
        let mut db = open(&d.0, &kb, 1);
        start(&mut db);
        for i in 1..=3 {
            (0..4).for_each(|k| work(&mut db, i * 10 + k));
            db.checkpoint().unwrap();
        }
        work(&mut db, 90);
        drop(db);
        for i in 0..3 {
            for (swap, pages) in [(true, true), (true, false), (false, true), (false, false)] {
                let c = Dir::new("placed");
                copy(&d.0, &c.0);
                if !pages {
                    std::fs::remove_file(c.0.join("data.pages")).unwrap();
                }
                let (newest, old) = (std::fs::read(c.data()).unwrap(), c.older()[i].clone());
                std::fs::copy(&old, c.data()).unwrap();
                if swap {
                    std::fs::write(&old, newest).unwrap();
                }
                // The last older part copied over the newest: just what a cut
                // leaves that a crash stopped, and what came after is nowhere.
                if !swap && i == 2 {
                    continue;
                }
                let before = files(&c.0);
                let e = try_open(&c.0, &kb, 1).err().unwrap_or_else(|| panic!("part {i}, swapped {swap}, page file {pages}: it opened"));
                assert!(files(&c.0) == before, "a file was changed ({e})");
                assert!(read_whole(&c.data()).is_err(), "part {i}, swapped {swap}: read as whole");
            }
        }
    }
}

/// A checkpoint that failed is tried again as it was, of an earlier place in
/// the log. The log isn't cut past it: once it is written, a start needs no
/// older part.
#[test]
fn a_checkpoint_tried_again_is_not_cut_past() {
    for kb in both() {
        let d = Dir::new("again");
        let mut db = open(&d.0, &kb, 1);
        start(&mut db);
        (0..5).for_each(|k| work(&mut db, k + 1));
        // Where the page file goes, there is a folder with something in it.
        std::fs::create_dir_all(d.0.join("data.pages/x")).unwrap();
        assert!(db.checkpoint().is_err());
        std::fs::remove_dir_all(d.0.join("data.pages")).unwrap();
        (5..9).for_each(|k| work(&mut db, k + 1));
        let mut job = db.begin_checkpoint().unwrap();
        job.write();
        db.finish_checkpoint(&mut job).unwrap();
        let want = all(&mut db);
        drop(db);
        std::fs::rename(d.0.join("data.parts"), d.0.join("away")).unwrap();
        let mut db = open(&d.0, &kb, 1);
        assert_eq!(all(&mut db), want);
        // And the next is cut as ever.
        db.checkpoint().unwrap();
        assert_eq!(d.older().len(), 1);
    }
}

/// Every new part may be read by whoever could read the last, and no one else.
#[test]
fn a_new_part_keeps_the_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::new("mode");
    let mut db = open(&d.0, &None, 1);
    start(&mut db);
    for mode in [0o600, 0o640] {
        std::fs::set_permissions(d.data(), PermissionsExt::from_mode(mode)).unwrap();
        (1..12).for_each(|i| work(&mut db, i));
        db.checkpoint().unwrap();
        assert_eq!(std::fs::metadata(d.data()).unwrap().permissions().mode() & 0o777, mode);
    }
    assert_eq!(d.older().len(), 2);
}
