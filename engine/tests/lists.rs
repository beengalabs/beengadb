//! Page files with many lists of blocks: checkpoint after checkpoint
//! into free pages, opened without reading what isn't asked for, and what
//! happens when a block turns out damaged while the file is in use.

use beenga_engine::db::{Db, Paging};
use beenga_engine::log::{Disk, Flush};
use beenga_engine::pages::{suspect_mark, Keys, Opened, PageWriter, PAGE};
use beenga_engine::store::Layered;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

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
        let d = std::env::temp_dir().join(format!("beenga-lists-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn pages(&self) -> PathBuf {
        self.0.join("db.pages")
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Map = Layered<u64, String>;

fn text(r: &mut Rng, most: u64) -> String {
    let n = r.below(most) as usize;
    "abcdefghij".repeat(n / 10 + 1)[..n].to_string()
}

/// Every answer the map gives is the sorted map's.
fn same(m: &Map, want: &BTreeMap<u64, String>, r: &mut Rng, when: &str) {
    assert_eq!(m.len(), want.len() as u64, "{when}");
    assert!(m.iter().map(|(k, v)| (*k, v.into_owned())).eq(want.iter().map(|(k, v)| (*k, v.clone()))), "{when}: other entries");
    for _ in 0..60 {
        let k = r.below(1 << 20);
        assert_eq!(m.get(&k).map(|v| v.into_owned()), want.get(&k).cloned(), "{when}: {k}");
        let hi = k + r.below(5000);
        assert!(m.range(k..hi).map(|(k, _)| *k).eq(want.range(k..hi).map(|(k, _)| *k)), "{when}: {k}..{hi}");
    }
}

/// Two maps, one of them now and then dropped and made anew, changed at
/// random and saved 40 times into one file. After each: the maps answer as
/// sorted maps do, every page is used or free and none twice, and with the
/// header copy just written damaged, the checkpoint before is still whole.
#[test]
fn many_checkpoints_into_one_file() {
    let run = |seed: u64| {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let dir = Dir::new(&format!("many{seed}"));
        let path = dir.pages();
        let (mut a, mut b) = (Map::new(), Map::new());
        let (mut wa, mut wb) = (BTreeMap::new(), BTreeMap::new());
        for _ in 0..60_000 {
            let (k, v) = (r.below(1 << 20), text(&mut r, 500));
            a.insert(k, v.clone());
            wa.insert(k, v);
        }
        let mut file = None;
        let mut before: Option<(BTreeMap<u64, String>, BTreeMap<u64, String>)> = None;
        let mut most = 0;
        for round in 0..40 {
            let when = format!("seed {seed}, round {round}");
            // Few or many changes, here and there or side by side, a big one, and wide deletes.
            let (n, from, span) = match r.below(5) {
                0 => (0, 0, 1),
                1 => (3, 0, 1 << 20),
                2 => (2000, 0, 1 << 20),
                _ => (1500, r.below(1 << 20), 20_000),
            };
            for i in 0..n {
                let k = (from + r.below(span)) % (1 << 20);
                for (m, w) in [(&mut a, &mut wa), (&mut b, &mut wb)] {
                    if r.below(3) == 0 {
                        assert_eq!(m.remove(&k), w.remove(&k), "{when}");
                    } else {
                        let v = text(&mut r, if i == 5 { 60_000 } else { 500 });
                        assert_eq!(m.insert(k, v.clone()), w.insert(k, v), "{when}");
                    }
                }
            }
            if r.below(6) == 0 {
                let lo = r.below(1 << 20);
                for k in wa.range(lo..lo + 200_000).map(|(k, _)| *k).collect::<Vec<_>>() {
                    a.remove(&k);
                    wa.remove(&k);
                }
            }
            if r.below(8) == 0 {
                (b, wb) = (Map::new(), BTreeMap::new());
            }
            let mut w = match &file {
                Some(f) => PageWriter::extend(f).unwrap(),
                None => PageWriter::create(&path, &Keys::plain()).unwrap(),
            };
            w.warm(if round % 2 == 0 { 1 << 20 } else { 0 });
            w.run("a", &a).unwrap();
            w.run(if round % 3 == 0 { "b" } else { "c" }, &b).unwrap();
            let (mut o, _) = w.commit(format!("round {round}").as_bytes(), 1 << 20).unwrap();
            a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
            b.rebase(Box::new(o.take::<u64, String>(if round % 3 == 0 { "b" } else { "c" }).unwrap()));
            o.file.check().unwrap_or_else(|e| panic!("{when}: {e}"));
            same(&a, &wa, &mut r, &when);
            same(&b, &wb, &mut r, &when);
            let (live, _) = o.file.pages();
            most = most.max(live);
            assert!(o.file.size() <= (3 * most + 40) * PAGE as u64, "{when}: {} pages for at most {most} in use", o.file.size() / PAGE as u64);
            // As the crash before the next one is written would leave it.
            if round > 0 {
                let (_, slot) = o.file.header_in_use();
                let torn = dir.0.join("torn.pages");
                std::fs::copy(&path, &torn).unwrap();
                let mut bytes = std::fs::read(&torn).unwrap();
                bytes[slot as usize * PAGE + 40] ^= 0x40;
                std::fs::write(&torn, &bytes).unwrap();
                let mut old = Opened::open(&torn, &Keys::plain(), 1 << 20, u64::MAX).unwrap_or_else(|e| panic!("{when}, the one before: {e}"));
                assert_eq!(old.tail, format!("round {}", round - 1).as_bytes(), "{when}");
                let (pa, pb) = before.take().unwrap();
                let (mut ma, mut mb) = (Map::new(), Map::new());
                ma.rebase(Box::new(old.take::<u64, String>("a").unwrap()));
                mb.rebase(Box::new(old.take::<u64, String>(if (round - 1) % 3 == 0 { "b" } else { "c" }).unwrap()));
                same(&ma, &pa, &mut r, &format!("{when}, the one before"));
                same(&mb, &pb, &mut r, &format!("{when}, the one before"));
            }
            before = Some((wa.clone(), wb.clone()));
            file = Some(o.file.clone());
            if r.below(4) == 0 {
                // Opened again, with nothing read but the tail.
                let mut o = Opened::open(&path, &Keys::plain(), 1 << 20, 0).unwrap();
                assert_eq!((o.file.cache_use().misses, o.file.cache_use().lists), (0, 0));
                (a, b) = (Map::new(), Map::new());
                a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
                b.rebase(Box::new(o.take::<u64, String>(if round % 3 == 0 { "b" } else { "c" }).unwrap()));
                same(&a, &wa, &mut r, &format!("{when}, opened again"));
                file = Some(o.file.clone());
            }
            let c = file.as_ref().unwrap().cache_use();
            assert!(c.listed <= 1 << 18, "{when}: {c:?}");
        }
    };
    std::thread::scope(|s| {
        for seed in 1..=4 {
            s.spawn(move || run(seed));
        }
    });
}

/// A few changes in a run of many lists: the lists they don't touch are
/// neither read nor written, and the tail stays small.
#[test]
fn untouched_lists_are_neither_read_nor_written() {
    let dir = Dir::new("untouched");
    let mut a = Map::new();
    for k in 0..150_000 {
        a.insert(k * 2, "x".repeat(400));
    }
    let mut w = PageWriter::create(&dir.pages(), &Keys::plain()).unwrap();
    w.run("a", &a).unwrap();
    let (_, first) = w.commit(b"", 1 << 20).unwrap();
    assert!(first.blocks > 3000, "{first:?}");
    let mut o = Opened::open(&dir.pages(), &Keys::plain(), 1 << 20, 0).unwrap();
    a = Map::new();
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    a.insert(100_001, "new".into());
    a.insert(200_001, "new".into());
    let read = o.file.cache_use();
    let mut w = PageWriter::extend(&o.file).unwrap();
    w.run("a", &a).unwrap();
    let (mut o, c) = w.commit(b"", 1 << 20).unwrap();
    // Two blocks, two lists, the tail in one page, and the header.
    assert_eq!((c.blocks, c.pages), (5, 6), "{c:?}");
    // The fresh file is blocks, 9 lists and the tail.
    assert_eq!(c.kept, first.blocks - 10 - 2, "every other block: {c:?} after {first:?}");
    let now = o.file.cache_use();
    assert!(now.lists <= 2 && now.misses - read.misses <= 2, "{now:?}");
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    assert_eq!(a.get(&200_001).unwrap().as_str(), "new");
    assert_eq!(a.len(), 150_002);
    o.file.check().unwrap();
    // Stored again as they were: nothing but the tail and the header.
    a.insert(100_001, "new".into());
    a.insert(5000, "x".repeat(400));
    let mut w = PageWriter::extend(&o.file).unwrap();
    w.run("a", &a).unwrap();
    let (mut o, c) = w.commit(b"", 1 << 20).unwrap();
    assert_eq!((c.blocks, c.pages), (1, 2), "{c:?}");
    // Lists are kept outside the cache up to a quarter of it, and no longer than their map.
    let mut a = Map::new();
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    assert_eq!(a.iter().count(), 150_002);
    let small = Opened::open(&dir.pages(), &Keys::plain(), 1 << 16, 0).map(|mut o| (o.take::<u64, String>("a").unwrap(), o.file.clone())).unwrap();
    let mut b = Map::new();
    b.rebase(Box::new(small.0));
    assert_eq!(b.iter().count(), 150_002);
    let listed = small.1.cache_use().listed;
    assert!(listed > 40_000 && listed <= 1 << 16, "{listed}");
    drop(b);
    assert_eq!(small.1.cache_use().listed, 0);
    assert!(small.1.cache_use().bytes > 0);
    small.1.drop_cache();
    assert_eq!(small.1.cache_use().bytes, 0);
}

/// A block that shrinks to next to nothing takes in the full one after it,
/// though that didn't change: small deletes don't leave a file of nearly
/// empty blocks.
#[test]
fn blocks_that_shrink_are_joined() {
    let dir = Dir::new("join");
    let mut a = Map::new();
    for k in 0..4000 {
        a.insert(k, "x".repeat(4000)); // four to a block
    }
    let mut w = PageWriter::create(&dir.pages(), &Keys::plain()).unwrap();
    w.run("a", &a).unwrap();
    let (mut o, first) = w.commit(b"", 1 << 20).unwrap();
    assert!((1000..1010).contains(&first.blocks), "{first:?}");
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    for k in (0..4000).step_by(8) {
        a.insert(k, "little".into());
        (k + 1..k + 4).for_each(|k| drop(a.remove(&k)));
    }
    let mut w = PageWriter::extend(&o.file).unwrap();
    w.run("a", &a).unwrap();
    o = w.commit(b"", 1 << 20).unwrap().0;
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    let (live, _) = o.file.pages();
    assert!(live < 520, "{live} pages in use for 500 blocks and 500 little rows");
    assert_eq!(a.iter().count(), 2500);
    o.file.check().unwrap();
}

fn open(dir: &Dir, check: u64) -> Db {
    let log = dir.0.join("db.log");
    let p = Paging { check, cache: 1 << 20, every: 0, ..Paging::new(dir.pages()) };
    Db::open_paged(p, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
}

/// A large file is opened without being read. A damaged block then fails the
/// statement that reads it, never answers, and the next opening finds the
/// mark, checks the file, sets it aside and replays the log.
#[test]
fn a_block_found_damaged_in_use() {
    let dir = Dir::new("damaged");
    let mut d = open(&dir, 0);
    d.execute("CREATE TABLE t (n BIGINT, s TEXT)").unwrap();
    for i in 0..40 {
        d.execute(&format!("INSERT INTO t (n, s) VALUES {}", (0..500).map(|j| format!("({}, '{}')", i * 500 + j, "y".repeat(100))).collect::<Vec<_>>().join(", "))).unwrap();
    }
    d.checkpoint().unwrap();
    let want = d.execute("SELECT * FROM t ORDER BY id").unwrap().rows().to_vec();
    drop(d);
    let mut b = std::fs::read(dir.pages()).unwrap();
    b[60 * PAGE + 700] ^= 1; // one of the blocks of rows
    std::fs::write(dir.pages(), b).unwrap();
    let mut d = open(&dir, 0);
    assert!(d.page_note().is_none() && d.replayed() == 0);
    assert_eq!(d.cache_use().unwrap().misses, 0, "nothing of the runs was read");
    assert!(d.execute("SELECT * FROM t WHERE id = 3").is_ok(), "other blocks still answer");
    assert!(!suspect_mark(&dir.pages()).exists());
    assert!(catch_unwind(AssertUnwindSafe(|| d.execute("SELECT * FROM t ORDER BY id"))).is_err());
    assert!(suspect_mark(&dir.pages()).exists());
    drop(d);
    let mut d = open(&dir, 0);
    assert!(d.page_note().unwrap().contains("set-aside"), "{:?}", d.page_note());
    assert_eq!(d.replayed(), 41);
    assert_eq!(d.execute("SELECT * FROM t ORDER BY id").unwrap().rows(), want);
    assert!(!suspect_mark(&dir.pages()).exists());
    // A mark beside a file that is whole: checked, used, and the mark goes.
    d.checkpoint().unwrap();
    drop(d);
    std::fs::write(suspect_mark(&dir.pages()), "x").unwrap();
    let d = open(&dir, 0);
    assert!(d.page_note().is_none() && d.replayed() == 0 && !suspect_mark(&dir.pages()).exists());
}

/// A block whose pages were used before: if the disk lost the later write
/// and gives the earlier block, it fails its check though it was a good
/// block of this file at that very place.
#[test]
fn an_older_block_in_the_same_pages_is_refused() {
    let dir = Dir::new("older");
    let mut a = Map::new();
    for k in 0..5000 {
        a.insert(k, format!("{k:0400}"));
    }
    let mut w = PageWriter::create(&dir.pages(), &Keys::plain()).unwrap();
    w.run("a", &a).unwrap();
    let mut o = w.commit(b"", 0).unwrap().0;
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    let mut old = std::fs::read(dir.pages()).unwrap();
    for i in 0..3 {
        for k in 0..5000 {
            a.insert(k, format!("{:0400}", k + i));
        }
        let mut w = PageWriter::extend(&o.file).unwrap();
        w.run("a", &a).unwrap();
        o = w.commit(b"", 0).unwrap().0;
        a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
        if i == 0 {
            old = std::fs::read(dir.pages()).unwrap();
        }
    }
    let now = std::fs::read(dir.pages()).unwrap();
    let mut tried = 0;
    for page in (2..now.len().min(old.len()) / PAGE).step_by(7) {
        let at = page * PAGE..(page + 1) * PAGE;
        if now[at.clone()] == old[at.clone()] {
            continue;
        }
        let mut b = now.clone();
        b[at.clone()].copy_from_slice(&old[at]);
        let one = dir.0.join("one.pages");
        std::fs::write(&one, b).unwrap();
        // Free pages may hold anything: only a block in use must fail.
        if is_used(&dir.pages(), page as u64) {
            tried += 1;
            assert!(Opened::open(&one, &Keys::plain(), 0, u64::MAX).is_err(), "page {page}");
        }
    }
    assert!(tried > 5, "{tried}");
}

fn is_used(path: &Path, page: u64) -> bool {
    let one = path.with_extension("used");
    let mut b = std::fs::read(path).unwrap();
    b[page as usize * PAGE + 200] ^= 1;
    std::fs::write(&one, b).unwrap();
    Opened::open(&one, &Keys::plain(), 0, u64::MAX).is_err()
}

/// A checkpoint that failed after its header copy reached the disk: the next
/// one takes that copy back before it writes over the pages it names, and
/// doesn't use its counter again.
#[test]
fn a_failed_checkpoint_whose_header_reached_the_disk() {
    let dir = Dir::new("failed");
    let mut a = Map::new();
    for k in 0..3000 {
        a.insert(k, format!("{k:0300}"));
    }
    let save = |f: Option<&std::sync::Arc<beenga_engine::pages::PageFile>>, m: &Map, blob: &[u8]| {
        let mut w = f.map_or_else(|| PageWriter::create(&dir.pages(), &Keys::plain()), PageWriter::extend).unwrap();
        w.run("a", m).unwrap();
        w.commit(blob, 0).unwrap().0
    };
    let mut o = save(None, &a, b"first");
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    // The failed one: this handle set out, and what it wrote is on the disk,
    // but it was told that it failed. Another handle writes in its place.
    drop(PageWriter::extend(&o.file).unwrap());
    let mut other = Opened::open(&dir.pages(), &Keys::plain(), 0, 0).unwrap();
    let mut b = Map::new();
    b.rebase(Box::new(other.take::<u64, String>("a").unwrap()));
    b.insert(5, "failed".into());
    save(Some(&other.file), &b, b"failed");
    let tail = || Opened::open(&dir.pages(), &Keys::plain(), 0, u64::MAX).unwrap().tail;
    assert_eq!(tail(), b"failed");
    // The next sets out, writes, and the machine stops before its header.
    a.insert(5, "second".into());
    let mut w = PageWriter::extend(&o.file).unwrap();
    w.run("a", &a).unwrap();
    assert_eq!(tail(), b"first");
    drop(w);
    let o = save(Some(&o.file), &a, b"second");
    assert_eq!(tail(), b"second");
    assert_eq!(o.file.header_in_use().0, 4, "counters 2 and 3 were spent on the ones that failed");
}

/// Once most of it is deleted, the end of the file is cut off.
#[test]
fn the_free_end_of_the_file_is_cut_off() {
    let dir = Dir::new("end");
    let mut a = Map::new();
    for k in 0..20_000 {
        a.insert(k, "x".repeat(400));
    }
    let mut w = PageWriter::create(&dir.pages(), &Keys::plain()).unwrap();
    w.run("a", &a).unwrap();
    let mut o = w.commit(b"", 1 << 20).unwrap().0;
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    for k in 100..20_000 {
        a.remove(&k);
    }
    for i in 0..5 {
        for k in 0..100 {
            a.insert(k, format!("{i}{}", "y".repeat(400))); // a block that stays holds the end where it is
        }
        let mut w = PageWriter::extend(&o.file).unwrap();
        w.run("a", &a).unwrap();
        o = w.commit(b"", 1 << 20).unwrap().0;
        a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    }
    o.file.check().unwrap();
    assert!(o.file.size() < 30 * PAGE as u64, "{}", o.file.size());
    PageWriter::extend(&o.file).unwrap();
    assert_eq!(std::fs::metadata(dir.pages()).unwrap().len(), o.file.size());
}

/// A reader still on the old file's blocks puts one in the cache after a
/// checkpoint freed it. The next writes another block in its place: whoever
/// reads that gets it, not the one in the cache.
#[test]
fn a_block_cached_after_it_was_freed_is_not_the_one_in_its_place() {
    let dir = Dir::new("late");
    let mut a = Map::new();
    for k in 0..4000 {
        a.insert(k, format!("{k:0300}"));
    }
    let mut w = PageWriter::create(&dir.pages(), &Keys::plain()).unwrap();
    w.run("a", &a).unwrap();
    let mut o = w.commit(b"", 1 << 26).unwrap().0;
    a.rebase(Box::new(o.take::<u64, String>("a").unwrap()));
    for round in 1..5u64 {
        for k in 0..4000 {
            a.insert(k, format!("{:0300}", k + round * 10_000));
        }
        let aside = a.freeze();
        let mut w = PageWriter::extend(&o.file).unwrap();
        w.run("a", &aside).unwrap();
        o = w.commit(b"", 1 << 26).unwrap().0;
        // The old blocks, through what was put aside.
        assert_eq!(aside.base_any().unwrap().downcast_ref::<beenga_engine::pages::Run<u64, String>>().map(|r| beenga_engine::store::Base::range(r, std::ops::Bound::Unbounded, std::ops::Bound::Unbounded).count()), Some(4000));
        a.land(Box::new(o.take::<u64, String>("a").unwrap()));
        drop(aside);
        assert!(a.iter().all(|(k, v)| *v == format!("{:0300}", *k + round * 10_000)), "round {round}");
    }
}
