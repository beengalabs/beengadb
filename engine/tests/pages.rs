//! Pages on disk: a database that checkpoints and reopens must give
//! every answer a database that never does gives, and a page file that can't
//! be trusted must never change an answer.

use beenga_engine::db::{Paging, Checkpointed};
use beenga_engine::log::Disk;
use beenga_engine::*;
use std::path::{Path, PathBuf};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, l: &[&'a str]) -> &'a str {
        l[self.below(l.len() as u64) as usize]
    }
}

/// A fresh folder under the system's temp folder, gone when dropped.
struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("beenga-pages-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
    fn log(&self) -> PathBuf {
        self.0.join("db.log")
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

fn paging(dir: &Dir, cache: usize, every: u64) -> Paging {
    Paging { path: dir.pages(), cache, every, ..Paging::new(dir.pages()) }
}

fn open(dir: &Dir, cache: usize, every: u64) -> Db {
    let log = dir.log();
    let (db, _) = Db::open_paged(paging(dir, cache, every), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap();
    db
}

fn show(rows: &[Vec<Value>]) -> Vec<String> {
    rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn answer(db: &mut Db, s: &str) -> Result<Vec<String>, String> {
    match db.execute(s) {
        Ok(o) => {
            let mut v = show(o.rows());
            if !s.contains("ORDER BY") {
                v.sort();
            }
            Ok(v)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn mirror(p: &mut Db, m: &mut Db, s: &str) {
    let a = p.execute(s).map(|o| show(o.rows())).map_err(|e| e.to_string());
    let b = m.execute(s).map(|o| show(o.rows())).map_err(|e| e.to_string());
    assert_eq!(a, b, "{s}");
}

const SCHEMA: &str = "CREATE TABLE region (name TEXT);
     CREATE TABLE product (name TEXT, code TEXT, UNIQUE INDEX by_code (code));
     CREATE TABLE customer IN region (name TEXT, email TEXT, UNIQUE INDEX by_email (email));
     CREATE TABLE orders IN customer (note TEXT);
     CREATE TABLE line IN orders ALSO product (qty BIGINT, price DECIMAL(12,2), tag TEXT, big BIGINT AS (qty * 2))";

fn text(r: &mut Rng) -> String {
    match r.below(30) {
        0 => "NULL".into(),
        // One value larger than a page: its block spans pages.
        1 => format!("'{}'", "w".repeat(20_000 + r.below(30_000) as usize)),
        2..=9 => format!("'{}'", "t".repeat(200 + r.below(600) as usize)),
        _ => format!("'{}'", r.pick(&["a", "b", "c"])),
    }
}

fn change(r: &mut Rng, tops: &mut bool) -> String {
    let (nc, no, nl, np) = (40, 120, 900, 12);
    match r.below(24) {
        0 => format!("INSERT INTO customer (region_id, name, email) VALUES ({}, 'c', {})", 1 + r.below(5), r.pick(&["NULL", "'x@a'", "'y@a'"]).replace('x', &r.below(400).to_string())),
        1 | 2 => format!("INSERT INTO orders (customer_id, note) VALUES ({}, {})", 1 + r.below(nc), text(r)),
        3..=9 => format!(
            "INSERT INTO line (orders_id, product_id, qty, price, tag) VALUES ({}, {}, {}, {}, {})",
            1 + r.below(no),
            1 + r.below(np),
            r.below(41) as i64 - 20,
            format!("{}.{:02}", r.below(200), r.below(100)),
            text(r)
        ),
        10 => format!("UPDATE line SET qty = {}, tag = {} WHERE id = {}", r.below(41) as i64 - 20, text(r), 1 + r.below(nl)),
        11 => format!("UPDATE line SET qty = qty + 1 WHERE orders_id = {}", 1 + r.below(no)),
        12 => format!("UPDATE orders SET customer_id = {} WHERE id = {}", 1 + r.below(nc), 1 + r.below(no)),
        13 => format!("UPDATE customer SET region_id = {} WHERE id = {}", 1 + r.below(5), 1 + r.below(nc)),
        14 => format!("DELETE FROM line WHERE id = {}", 1 + r.below(nl)),
        15 => format!("DELETE FROM {} WHERE id = {}", r.pick(&["orders", "customer"]), 1 + r.below(no)),
        16 => format!("DELETE FROM product WHERE id = {}", 1 + r.below(np)),
        17 => r.pick(&["BEGIN", "COMMIT", "ROLLBACK", "COMMIT"]).to_string(),
        18 => r
            .pick(&["CREATE INDEX cq ON line (customer_id, qty)", "CREATE INDEX q ON line (qty)", "CREATE INDEX t ON line (tag)", "DROP INDEX cq ON line", "DROP INDEX q ON line", "DROP INDEX t ON line"])
            .to_string(),
        19 if !*tops => {
            *tops = true;
            "CREATE TOP LIST tq ON customer BY SUM(line.qty)".to_string()
        }
        19 => r.pick(&["CREATE TOP LIST tc ON customer IN region BY COUNT(line.*)", "DROP TOP LIST tc"]).to_string(),
        20 => format!("UPDATE product SET code = {} WHERE id = {}", r.pick(&["NULL", "'p1'", "'p2'", "'p3'"]), 1 + r.below(np)),
        21 => "CREATE TABLE note IN customer (body TEXT)".to_string(),
        22 => "DROP TABLE note".to_string(),
        _ => format!("UPDATE line SET price = price + 1 WHERE customer_id = {}", 1 + r.below(nc)),
    }
}

fn questions(r: &mut Rng) -> Vec<String> {
    let k = 1 + r.below(40);
    let o = 1 + r.below(120);
    vec![
        format!("SELECT id, qty, tag FROM line WHERE customer_id = {k}"),
        format!("SELECT id, note FROM orders WHERE customer_id = {k}"),
        format!("SELECT COUNT(*), SUM(qty), SUM(price), COUNT(tag) FROM line WHERE customer_id = {k}"),
        format!("SELECT COUNT(*), SUM(qty) FROM line WHERE orders_id = {o}"),
        "SELECT customer_id, COUNT(*), SUM(qty) FROM line GROUP BY customer_id".into(),
        "SELECT region_id, COUNT(*), SUM(price) FROM line GROUP BY region_id".into(),
        "SELECT MIN(qty), MAX(qty) FROM line".into(),
        format!("SELECT MIN(qty), MAX(qty) FROM line WHERE customer_id = {k}"),
        "SELECT id FROM line WHERE qty BETWEEN -3 AND 4".into(),
        "SELECT id FROM line WHERE tag = 'a'".into(),
        format!("SELECT id, big FROM line WHERE product_id = {}", 1 + r.below(12)),
        "SELECT id, code FROM product WHERE code = 'p1'".into(),
        "SELECT c.id, COUNT(l.id) FROM customer c JOIN line l ON l.customer_id = c.id GROUP BY c.id ORDER BY c.id".into(),
        "SELECT id, email FROM customer WHERE email IS NOT NULL ORDER BY email, id".into(),
        "SHOW INDEX FROM line".into(),
        "SHOW INDEX FROM customer".into(),
        "SHOW TOP LISTS".into(),
        "SHOW TABLES".into(),
    ]
}

fn everything() -> Vec<String> {
    ["region", "product", "customer", "orders", "line"].iter().map(|t| format!("SELECT * FROM {t}")).collect()
}

#[test]
fn checkpoints_and_restarts_change_no_answer() {
    let (mut checkpoints, mut reopens, mut asked, mut steps, mut misses) = (0, 0, 0, 0, 0u64);
    let (mut fresh, mut adding) = (0, 0);
    for seed in 1..=6u64 {
        let dir = Dir::new(&format!("same{seed}"));
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        // A cache of three blocks or so: most reads go to disk.
        let cache = 50_000;
        let every = 50 + r.below(400);
        let mut p = open(&dir, cache, every);
        let mut m = Db::in_memory();
        p.execute_all(SCHEMA).unwrap();
        m.execute_all(SCHEMA).unwrap();
        for s in ["INSERT INTO region (name) VALUES ('r')"; 4].iter().chain(["INSERT INTO product (name, code) VALUES ('p', NULL)"; 12].iter()) {
            mirror(&mut p, &mut m, s);
        }
        let mut tops = false;
        for step in 0..700 {
            let s = change(&mut r, &mut tops);
            mirror(&mut p, &mut m, &s);
            steps += 1;
            if !p.in_transaction() {
                match r.below(40) {
                    // Most checkpoints add to the file in use; one in four
                    // writes a fresh file. Automatic ones choose for themselves.
                    0 if r.below(4) == 0 => {
                        assert!(p.checkpoint_fresh().unwrap().written.fresh);
                        checkpoints += 1;
                        fresh += 1;
                    }
                    0 => {
                        if !p.checkpoint().unwrap().written.fresh {
                            adding += 1;
                        }
                        checkpoints += 1;
                    }
                    1 | 2 => {
                        if let Some(c) = p.cache_use() {
                            misses += c.misses;
                        }
                        drop(p);
                        p = open(&dir, cache, every);
                        assert!(p.page_note().is_none(), "seed {seed} step {step}: {:?}", p.page_note());
                        reopens += 1;
                    }
                    _ => {}
                }
            }
            if let Err(e) = p.check_kept() {
                panic!("seed {seed} step {step} after {s}: {e}");
            }
            if step % 5 == 0 {
                for q in questions(&mut r) {
                    assert_eq!(answer(&mut p, &q), answer(&mut m, &q), "seed {seed} step {step}: {q}");
                    asked += 1;
                }
            }
            if step % 50 == 0 {
                for q in everything() {
                    assert_eq!(answer(&mut p, &q), answer(&mut m, &q), "seed {seed} step {step}: {q}");
                }
            }
        }
        if p.in_transaction() {
            mirror(&mut p, &mut m, "COMMIT");
        }
        p.execute("CHECKPOINT").unwrap();
        drop(p);
        let mut p = open(&dir, cache, 0);
        assert_eq!(p.replayed(), 0, "a restart right after a checkpoint replays nothing");
        for q in everything() {
            assert_eq!(answer(&mut p, &q), answer(&mut m, &q), "seed {seed} at the end: {q}");
        }
        // The rows really are on pages: the file is bigger than the
        // changes held in memory, and reading every row went to disk.
        assert_eq!(p.changed(), 0);
        let c = p.cache_use().unwrap();
        assert!(c.misses > 0 && c.bytes <= cache + 60_000, "seed {seed}: {c:?}");
    }
    assert_eq!(steps, 4200);
    assert!(checkpoints > 50 && reopens > 100 && asked > 10_000 && misses > 1000, "{checkpoints} {reopens} {asked} {misses}");
    assert!(fresh > 5 && adding > 25, "fresh {fresh}, adding {adding}");
}

/// A database too big for its cache: reads come from pages, a few blocks
/// at a time, and the answers are the same.
#[test]
fn more_rows_than_the_cache_holds() {
    let dir = Dir::new("big");
    let mut p = open(&dir, 200_000, 0);
    let mut m = Db::in_memory();
    let schema = "CREATE TABLE customer (name TEXT); CREATE TABLE orders IN customer (total BIGINT, note TEXT, INDEX by_total (total))";
    p.execute_all(schema).unwrap();
    m.execute_all(schema).unwrap();
    let mut batch = String::from("INSERT INTO customer (name) VALUES ('a')");
    for _ in 1..500 {
        batch.push_str(", ('a')");
    }
    mirror(&mut p, &mut m, &batch);
    let mut r = Rng(77);
    for c in 0..40 {
        let mut s = String::from("INSERT INTO orders (customer_id, total, note) VALUES ");
        for i in 0..500 {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(&format!("({}, {}, '{}')", 1 + r.below(500), r.below(100_000), "n".repeat(50 + c)));
        }
        mirror(&mut p, &mut m, &s);
    }
    let c: Checkpointed = p.checkpoint().unwrap();
    assert!(c.bytes > 1_000_000, "{c:?}");
    drop(p);
    let mut p = open(&dir, 200_000, 0);
    for k in [1, 77, 250, 500] {
        for q in [format!("SELECT id, total FROM orders WHERE customer_id = {k}"), format!("SELECT COUNT(*), SUM(total) FROM orders WHERE customer_id = {k}")] {
            assert_eq!(answer(&mut p, &q), answer(&mut m, &q), "{q}");
        }
    }
    for q in ["SELECT id FROM orders WHERE total BETWEEN 500 AND 900", "SELECT MAX(total), MIN(total) FROM orders", "SELECT COUNT(*) FROM orders WHERE note LIKE 'nnnn%'"] {
        assert_eq!(answer(&mut p, q), answer(&mut m, q), "{q}");
    }
    let used = p.cache_use().unwrap();
    assert!(used.bytes <= 200_000 + 40_000, "the cache stays near its size: {used:?}");
    assert!(used.misses > 50, "{used:?}");
}

fn shop(dir: &Dir) -> Db {
    let mut p = open(dir, 1 << 20, 0);
    p.execute_all("CREATE TABLE customer (name TEXT, secret TEXT); CREATE TABLE orders IN customer (total BIGINT)").unwrap();
    for i in 0..300 {
        p.execute(&format!("INSERT INTO customer (name, secret) VALUES ('c{i}', 'PLAINTEXT-SECRET-{i}')")).unwrap();
        p.execute(&format!("INSERT INTO orders (customer_id, total) VALUES ({}, {i})", 1 + i % 300)).unwrap();
    }
    p
}

fn dump(db: &mut Db) -> Vec<String> {
    let mut v = answer(db, "SELECT * FROM customer").unwrap();
    v.extend(answer(db, "SELECT * FROM orders").unwrap());
    v
}

/// Every way the page file can be wrong: each is set aside, the log is
/// replayed from the start, and the answers are those of the log.
#[test]
fn a_page_file_that_cant_be_trusted_is_set_aside() {
    let damage: Vec<(&str, Box<dyn Fn(&Path)>)> = vec![
        // Pages 0 and 1 are the header copies: the first block is page 2.
        ("one byte changed in a block", Box::new(|p: &Path| flip(p, 2 * 16384 + 100))),
        ("one byte changed in the header", Box::new(|p: &Path| flip(p, 30))),
        ("one byte changed in the tail", Box::new(|p: &Path| {
            let n = std::fs::metadata(p).unwrap().len();
            flip(p, n - 16384 + 50)
        })),
        ("cut short by a page", Box::new(|p: &Path| {
            let n = std::fs::metadata(p).unwrap().len();
            std::fs::OpenOptions::new().write(true).open(p).unwrap().set_len(n - 16384).unwrap()
        })),
        ("cut short mid-page", Box::new(|p: &Path| {
            let n = std::fs::metadata(p).unwrap().len();
            std::fs::OpenOptions::new().write(true).open(p).unwrap().set_len(n - 100).unwrap()
        })),
        ("empty", Box::new(|p: &Path| std::fs::write(p, b"").unwrap())),
        ("not a page file", Box::new(|p: &Path| std::fs::write(p, vec![7u8; 16384 * 3]).unwrap())),
        // Two one-page blocks holding as many entries as each other, so
        // that only the page number in each block's check tells them apart.
        ("two blocks swapped", Box::new(|p: &Path| {
            let mut b = std::fs::read(p).unwrap();
            let pages = b.len() / 16384;
            let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
            let one_page = |b: &[u8], n: usize| (u32_at(b, n * 16384) as usize) + 36 <= 16384;
            let count = |b: &[u8], n: usize| u32_at(b, n * 16384 + 36);
            // The tail block is the last page: it is left alone.
            let (x, y) = (2..pages - 1)
                .flat_map(|x| (x + 1..pages - 1).map(move |y| (x, y)))
                .find(|&(x, y)| one_page(&b, x) && one_page(&b, y) && count(&b, x) == count(&b, y))
                .expect("two blocks of one page with as many entries");
            let (a, c) = (x * 16384, y * 16384);
            let first = b[a..a + 16384].to_vec();
            let second = b[c..c + 16384].to_vec();
            b[a..a + 16384].copy_from_slice(&second);
            b[c..c + 16384].copy_from_slice(&first);
            std::fs::write(p, b).unwrap();
        })),
    ];
    for (what, hurt) in damage {
        let dir = Dir::new("bad");
        let mut p = shop(&dir);
        p.checkpoint().unwrap();
        p.execute("INSERT INTO customer (name, secret) VALUES ('after', 'x')").unwrap();
        let want = dump(&mut p);
        drop(p);
        hurt(&dir.pages());
        let mut p = open(&dir, 1 << 20, 0);
        let note = p.page_note().unwrap_or_else(|| panic!("{what}: used without a note")).to_string();
        assert!(note.contains("set-aside") || note.contains("moved"), "{what}: {note}");
        assert_eq!(p.replayed(), 603, "{what}: the whole log is replayed");
        assert_eq!(dump(&mut p), want, "{what}");
        assert!(!dir.pages().exists(), "{what}: the bad file is out of the way");
        // And the next checkpoint makes a good one again.
        p.checkpoint().unwrap();
        drop(p);
        let mut p = open(&dir, 1 << 20, 0);
        assert!(p.page_note().is_none(), "{what}");
        assert_eq!(p.replayed(), 0, "{what}");
        assert_eq!(dump(&mut p), want, "{what}");
    }
}

fn flip(p: &Path, at: u64) {
    let mut b = std::fs::read(p).unwrap();
    b[at as usize] ^= 0x40;
    std::fs::write(p, b).unwrap();
}

/// A page file from an earlier checkpoint of the same log is fine: the log
/// after it is replayed. A page file from another log, or a log that lost its
/// end before the checkpoint, is an error, and nothing is set aside.
#[test]
fn a_page_file_and_a_log_that_dont_belong_together() {
    // An older page file: copy it aside, carry on, put it back.
    let dir = Dir::new("old");
    let mut p = shop(&dir);
    p.checkpoint().unwrap();
    std::fs::copy(dir.pages(), dir.0.join("old.pages")).unwrap();
    for i in 0..50 {
        p.execute(&format!("UPDATE orders SET total = total + {} WHERE customer_id = {}", i + 1, 1 + i)).unwrap();
    }
    p.checkpoint().unwrap();
    let want = dump(&mut p);
    drop(p);
    std::fs::copy(dir.0.join("old.pages"), dir.pages()).unwrap();
    let mut p = open(&dir, 1 << 20, 0);
    assert!(p.page_note().is_none());
    assert_eq!(p.replayed(), 50, "the log after the older checkpoint is replayed");
    assert_eq!(dump(&mut p), want);
    drop(p);

    // A page file from another database.
    let other = Dir::new("other");
    let mut q = shop(&other);
    q.execute("INSERT INTO customer (name) VALUES ('different')").unwrap();
    q.checkpoint().unwrap();
    drop(q);
    std::fs::copy(other.pages(), dir.pages()).unwrap();
    let log = dir.log();
    let e = Db::open_paged(paging(&dir, 1 << 20, 0), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).err().expect("refused");
    assert!(e.to_string().contains("different histories") || e.to_string().contains("ends at byte"), "{e}");
    assert!(dir.pages().exists(), "nothing is set aside: the log is what's wrong, or the pair is");

    // A page file from another database whose checkpoint falls inside this
    // log: the hash at that point differs.
    let twin = Dir::new("twin");
    let mut q = open(&twin, 1 << 20, 0);
    q.execute_all("CREATE TABLE customer (name TEXT, secret TEXT); CREATE TABLE orders IN customer (total BIGINT)").unwrap();
    q.execute("INSERT INTO customer (name, secret) VALUES ('not the same', 'x')").unwrap();
    q.checkpoint().unwrap();
    drop(q);
    std::fs::copy(twin.pages(), dir.pages()).unwrap();
    let e = Db::open_paged(paging(&dir, 1 << 20, 0), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).err().expect("refused");
    assert!(e.to_string().contains("different histories"), "{e}");

    // A log cut back to before its checkpoint.
    let lost = Dir::new("lost");
    let mut q = shop(&lost);
    let short = std::fs::metadata(lost.log()).unwrap().len();
    q.execute("INSERT INTO customer (name) VALUES ('late')").unwrap();
    q.checkpoint().unwrap();
    drop(q);
    std::fs::OpenOptions::new().write(true).open(lost.log()).unwrap().set_len(short).unwrap();
    let log = lost.log();
    let e = Db::open_paged(paging(&lost, 1 << 20, 0), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).err().expect("refused");
    assert!(e.to_string().contains("before the checkpoint"), "{e}");
}

/// A crash while a checkpoint is written leaves the old page file, or none,
/// and a ".new" file beside it, which the next open removes.
#[test]
fn a_crash_while_writing_a_checkpoint() {
    let dir = Dir::new("crash");
    let mut p = shop(&dir);
    p.checkpoint().unwrap();
    p.execute("INSERT INTO customer (name) VALUES ('later')").unwrap();
    let want = dump(&mut p);
    drop(p);
    let mut half = dir.pages().into_os_string();
    half.push(".new");
    std::fs::write(&half, vec![1u8; 16384 * 2 + 77]).unwrap();
    let mut p = open(&dir, 1 << 20, 0);
    assert!(p.page_note().is_none());
    assert_eq!(p.replayed(), 1);
    assert_eq!(dump(&mut p), want);
    assert!(!PathBuf::from(&half).exists());
}

/// Checkpoints wait for an open transaction, and a database without pages
/// says it has none.
#[test]
fn checkpoint_refusals() {
    let dir = Dir::new("refuse");
    let mut p = shop(&dir);
    p.execute("BEGIN").unwrap();
    p.execute("INSERT INTO customer (name) VALUES ('open')").unwrap();
    assert!(p.execute("CHECKPOINT").unwrap_err().to_string().contains("waits for the open transaction"));
    p.execute("ROLLBACK").unwrap();
    p.execute("CHECKPOINT").unwrap();
    let mut m = Db::in_memory();
    assert!(m.execute("CHECKPOINT").unwrap_err().to_string().contains("no pages"));
}

/// The automatic checkpoint runs once enough entries have changed, and
/// keeps what is held in memory below that.
#[test]
fn automatic_checkpoints_bound_memory() {
    let dir = Dir::new("auto");
    let mut p = open(&dir, 1 << 20, 500);
    p.execute_all("CREATE TABLE customer (name TEXT); CREATE TABLE orders IN customer (total BIGINT)").unwrap();
    let mut most = 0;
    for i in 0..3000 {
        p.execute(&format!("INSERT INTO customer (name) VALUES ('c{i}')")).unwrap();
        most = most.max(p.changed());
    }
    assert!(most < 500 + 10, "changes in memory stayed under the limit: {most}");
    assert!(dir.pages().exists());
    drop(p);
    let p = open(&dir, 1 << 20, 500);
    assert!(p.replayed() < 250, "only the tail is replayed: {}", p.replayed());
}

#[cfg(feature = "crypto")]
mod sealed {
    use super::*;
    use beenga_engine::pages;
    use beenga_engine::sealed::{Keys, Sealed};

    fn keys() -> (Keys, Vec<u8>) {
        let k = Keys::generate().unwrap();
        let b = k.to_bytes();
        (k, b)
    }

    fn open_sealed(dir: &Dir, kb: &[u8], page_keys: pages::Keys) -> Result<Db, Error> {
        let log = dir.log();
        let k = Keys::from_bytes(kb).unwrap();
        let p = Paging { keys: page_keys, ..paging(dir, 50_000, 0) };
        Db::open_paged(p, move |hint| {
            let disk = Disk::open(&log, Flush::Never)?;
            Ok(match hint {
                Some(h) => Box::new(Sealed::open_at(disk, &k, h)?),
                None => Box::new(Sealed::open_or_create(disk, &k)?),
            })
        })
        .map(|(db, _)| db)
    }

    fn sealed_keys(kb: &[u8]) -> pages::Keys {
        pages::Keys::sealed(Keys::from_bytes(kb).unwrap())
    }

    /// A sealed database's page file holds no text of its own, and opens
    /// again from the record its checkpoint names.
    #[test]
    fn sealed_pages_hide_the_rows_and_open_again() {
        let dir = Dir::new("sealed");
        let (_, kb) = keys();
        let mut p = open_sealed(&dir, &kb, sealed_keys(&kb)).unwrap();
        let mut m = Db::in_memory();
        p.execute_all(SCHEMA).unwrap();
        m.execute_all(SCHEMA).unwrap();
        for s in ["INSERT INTO region (name) VALUES ('PLAINREGION')"; 4].iter().chain(["INSERT INTO product (name, code) VALUES ('PLAINPRODUCT', NULL)"; 12].iter()) {
            mirror(&mut p, &mut m, s);
        }
        let mut r = Rng(41);
        let mut tops = false;
        let mut reopens = 0;
        let mut adding = 0;
        for step in 0..400 {
            let s = change(&mut r, &mut tops);
            mirror(&mut p, &mut m, &s);
            if !p.in_transaction() && r.below(25) == 0 {
                if !p.checkpoint().unwrap().written.fresh {
                    adding += 1;
                }
                drop(p);
                p = open_sealed(&dir, &kb, sealed_keys(&kb)).unwrap();
                assert!(p.page_note().is_none(), "step {step}: {:?}", p.page_note());
                assert_eq!(p.replayed(), 0);
                reopens += 1;
            }
            if step % 10 == 0 {
                for q in questions(&mut r) {
                    assert_eq!(answer(&mut p, &q), answer(&mut m, &q), "step {step}: {q}");
                }
            }
        }
        assert!(reopens > 5, "{reopens}");
        assert!(adding > 3, "checkpoints that added sealed blocks to the file: {adding}");
        if p.in_transaction() {
            mirror(&mut p, &mut m, "COMMIT");
        }
        p.execute("CHECKPOINT").unwrap();
        drop(p);
        let bytes = std::fs::read(dir.pages()).unwrap();
        for word in ["PLAINREGION", "PLAINPRODUCT", "customer", "orders", "ttttt"] {
            assert!(!bytes.windows(word.len()).any(|w| w == word.as_bytes()), "{word} is readable in the sealed page file");
        }
        // The same check on a plain page file finds them: the search works.
        let plain = Dir::new("sealed-control");
        let mut q = open(&plain, 50_000, 0);
        q.execute_all(SCHEMA).unwrap();
        q.execute("INSERT INTO region (name) VALUES ('PLAINREGION')").unwrap();
        q.execute("CHECKPOINT").unwrap();
        let pb = std::fs::read(plain.pages()).unwrap();
        assert!(pb.windows(11).any(|w| w == b"PLAINREGION") && pb.windows(8).any(|w| w == b"customer"));
        let mut p = open_sealed(&dir, &kb, sealed_keys(&kb)).unwrap();
        for q in everything() {
            assert_eq!(answer(&mut p, &q), answer(&mut m, &q), "{q}");
        }
    }

    /// Wrong keys, no keys, or a plain page file beside a sealed log: the
    /// page file isn't used, and the log, which the right keys open, is.
    #[test]
    fn sealed_pages_need_their_keys() {
        let dir = Dir::new("sealed-keys");
        let (_, kb) = keys();
        let (_, other) = keys();
        let mut p = open_sealed(&dir, &kb, sealed_keys(&kb)).unwrap();
        p.execute_all("CREATE TABLE customer (name TEXT)").unwrap();
        p.execute("INSERT INTO customer (name) VALUES ('a')").unwrap();
        p.execute("CHECKPOINT").unwrap();
        drop(p);
        let saved = std::fs::read(dir.pages()).unwrap();
        let cases: Vec<(&str, pages::Keys, &str)> = vec![
            ("other keys", sealed_keys(&other), "other keys"),
            ("no keys", pages::Keys::plain(), "needs the database's keys"),
        ];
        for (what, pk, says) in cases {
            std::fs::write(dir.pages(), &saved).unwrap();
            let mut p = open_sealed(&dir, &kb, pk).unwrap();
            let note = p.page_note().unwrap_or_else(|| panic!("{what}: used")).to_string();
            assert!(note.contains(says), "{what}: {note}");
            assert_eq!(answer(&mut p, "SELECT name FROM customer").unwrap(), vec!["a"], "{what}");
        }
        // A plain page file where a sealed one belongs.
        let mut p = open_sealed(&dir, &kb, pages::Keys::plain()).unwrap();
        p.execute("CHECKPOINT").unwrap(); // written plain, as asked
        drop(p);
        let p = open_sealed(&dir, &kb, sealed_keys(&kb)).unwrap();
        assert!(p.page_note().unwrap().contains("isn't sealed but the database is"), "{:?}", p.page_note());
    }

    /// The sealed log opened from a record must be the record the mark
    /// names: a mark from another file is refused.
    #[test]
    fn a_sealed_log_refuses_a_mark_that_isnt_its_own() {
        let dir = Dir::new("sealed-mark");
        let (_, kb) = keys();
        let mut p = open_sealed(&dir, &kb, sealed_keys(&kb)).unwrap();
        p.execute_all("CREATE TABLE customer (name TEXT)").unwrap();
        for i in 0..20 {
            p.execute(&format!("INSERT INTO customer (name) VALUES ('c{i}')")).unwrap();
        }
        let good = p.into_medium().unwrap().mark();
        let k = Keys::from_bytes(&kb).unwrap();
        let mut bad = good.clone();
        bad[0] ^= 1; // another record number
        assert!(Sealed::open_at(Disk::open(&dir.log(), Flush::Never).unwrap(), &k, &bad).is_err());
        let mut far = good.clone();
        far[16] ^= 4; // another place on disk
        assert!(Sealed::open_at(Disk::open(&dir.log(), Flush::Never).unwrap(), &k, &far).is_err());
        assert!(Sealed::open_at(Disk::open(&dir.log(), Flush::Never).unwrap(), &k, &good).is_ok());
    }
}

/// A scan from pages reads each block about once, whatever order the ids
/// are in, and gives rows in id order as a scan in memory does. So does
/// building an index. Owners are picked at random, so ids don't follow keys,
/// and two tables share each owner, so rows of the same depth are mixed.
/// Six tables, 47,610 rows: enough that the page file has many blocks and
/// one customer's rows sit in a few of them.
fn warehouse(dir: &Dir) -> Db {
    let mut db = open(dir, 1 << 20, 0);
    db.execute_all("CREATE TABLE region (name TEXT); CREATE TABLE customer IN region (name TEXT); CREATE TABLE orders IN customer (n INT); CREATE TABLE line IN orders (qty INT, note TEXT); CREATE TABLE payment IN customer (amount INT); CREATE TABLE tag IN orders (word TEXT)").unwrap();
    let mut r = Rng(0x5ca7);
    let ins = |db: &mut Db, t: &str, cols: &str, v: Vec<String>| {
        for c in v.chunks(500) {
            db.execute(&format!("INSERT INTO {t} ({cols}) VALUES {}", c.join(","))).unwrap();
        }
    };
    ins(&mut db, "region", "name", (0..10).map(|i| format!("('r{i}')")).collect());
    ins(&mut db, "customer", "region_id, name", (0..600).map(|i| format!("({}, 'c{i}')", 1 + r.below(10))).collect());
    ins(&mut db, "orders", "customer_id, n", (0..5000).map(|i| format!("({}, {i})", 1 + r.below(600))).collect());
    ins(&mut db, "line", "orders_id, qty, note", (0..30000).map(|i| format!("({}, {}, 'line {i}')", 1 + r.below(5000), r.below(9))).collect());
    ins(&mut db, "payment", "customer_id, amount", (0..4000).map(|i| format!("({}, {i})", 1 + r.below(600))).collect());
    ins(&mut db, "tag", "orders_id, word", (0..8000).map(|i| format!("({}, 'w{}')", 1 + r.below(5000), i % 13)).collect());
    db
}

#[test]
fn a_scan_from_pages_reads_each_block_once() {
    let dir = Dir::new("scan");
    let mut db = warehouse(&dir);
    let queries = [
        "SELECT id, qty, note FROM line",
        "SELECT id, orders_id FROM line WHERE qty = 3",
        "SELECT COUNT(*), SUM(qty) FROM line WHERE note LIKE '%7'",
        "SELECT * FROM orders",
        "SELECT * FROM payment",
        "SELECT id, word FROM tag WHERE word = 'w3'",
        "SELECT id, name FROM customer",
        "SELECT * FROM region",
    ];
    // In memory: no page file yet, so every scan goes by id.
    let want: Vec<Vec<String>> = queries.iter().map(|q| show(db.execute(q).unwrap().rows())).collect();
    db.checkpoint().unwrap();
    drop(db);
    let blocks = std::fs::metadata(dir.pages()).unwrap().len() / beenga_engine::pages::PAGE as u64;
    let mut db = open(&dir, 1 << 20, 0);
    for (q, w) in queries.iter().zip(&want) {
        let before = db.cache_use().unwrap().misses;
        let got = show(db.execute(q).unwrap().rows());
        let read = db.cache_use().unwrap().misses - before;
        assert_eq!(&got, w, "{q}: the same rows, in the same order");
        assert!(read <= blocks, "{q}: {read} blocks read, the file has {blocks}");
    }
    let before = db.cache_use().unwrap().misses;
    db.execute("CREATE INDEX q ON line (qty)").unwrap();
    let read = db.cache_use().unwrap().misses - before;
    assert!(read <= blocks, "CREATE INDEX: {read} blocks read, the file has {blocks}");
    let mut got = show(db.execute("SELECT id, orders_id FROM line WHERE qty = 3").unwrap().rows());
    let mut w = want[1].clone();
    got.sort();
    w.sort();
    assert_eq!(got, w, "the new index finds the same rows");
    assert!(db.execute("EXPLAIN SELECT id FROM line WHERE qty = 3").map(|o| show(o.rows()).join(" ")).unwrap_or_default().contains("q"), "the query uses the index");
}

/// From pages, one owner's rows cost the blocks they sit in and the block
/// with the owner's id: the rows found aren't looked up again by id, which
/// would read a block of the ids for nearly every row. Each query starts on
/// a server just opened, so nothing it needs is in the cache by luck of an
/// earlier query.
#[test]
fn an_owners_rows_from_pages_read_only_their_blocks() {
    let dir = Dir::new("ownerblocks");
    let mut db = warehouse(&dir);
    let queries: Vec<String> = [3, 57, 311, 600]
        .iter()
        .flat_map(|c| {
            [
                format!("SELECT id, qty, note FROM line WHERE customer_id = {c}"),
                format!("SELECT id, word FROM tag WHERE customer_id = {c}"),
                format!("SELECT id, amount FROM payment WHERE customer_id = {c}"),
                format!("SELECT c.id, l.id, l.qty FROM customer c JOIN line l ON l.customer_id = c.id WHERE c.id = {c}"),
            ]
        })
        .chain([7, 2500, 4999].iter().map(|o| format!("SELECT id, qty FROM line WHERE orders_id = {o}")))
        .collect();
    let want: Vec<Vec<String>> = queries.iter().map(|q| show(db.execute(q).unwrap().rows())).collect();
    db.checkpoint().unwrap();
    drop(db);
    let mut most = 0;
    let mut rows = 0;
    for (q, w) in queries.iter().zip(&want) {
        let mut db = open(&dir, 1 << 20, 0);
        db.drop_cache();
        let before = db.cache_use().unwrap().misses;
        let got = show(db.execute(q).unwrap().rows());
        let read = db.cache_use().unwrap().misses - before;
        assert_eq!(&got, w, "{q}: the same rows, in the same order");
        assert!(read <= OWNER_BLOCKS, "{q}: {read} blocks read for {} rows, at most {OWNER_BLOCKS} expected", got.len());
        most = most.max(read);
        rows += got.len();
    }
    // The bound means something only if the queries found rows and read blocks.
    assert!(rows > 400, "the queries found {rows} rows");
    assert!(most >= 2, "the most blocks any query read was {most}");
}

/// The block with the owner's id, and up to three that one customer's rows
/// sit in. The queries of the test read 2 or 3; looking each row up by id
/// read 39 for the first of them.
const OWNER_BLOCKS: u64 = 4;

/// A filter on any owner's id reads only that owner's rows, at every level,
/// and answers as a full read does, in the same order: in memory, then from
/// pages with changes on top. The full read is the same filter written so
/// it can't be looked up (`+ 0`).
#[test]
fn owner_lookups_at_every_level_match_full_reads() {
    let dir = Dir::new("owners");
    let mut db = open(&dir, 1 << 20, 0);
    db.execute_all(
        "CREATE TABLE region (name TEXT); CREATE TABLE customer IN region (name TEXT);
         CREATE TABLE orders IN customer (n INT); CREATE TABLE line IN orders (qty INT, note TEXT);
         CREATE TABLE payment IN customer (amount INT); CREATE TABLE tag IN orders (word TEXT)",
    )
    .unwrap();
    let mut r = Rng(0x0e7e);
    let ins = |db: &mut Db, t: &str, cols: &str, v: Vec<String>| {
        for c in v.chunks(400) {
            db.execute(&format!("INSERT INTO {t} ({cols}) VALUES {}", c.join(","))).unwrap();
        }
    };
    ins(&mut db, "region", "name", (0..6).map(|i| format!("('r{i}')")).collect());
    ins(&mut db, "customer", "region_id, name", (0..120).map(|i| format!("({}, 'c{i}')", 1 + r.below(6))).collect());
    ins(&mut db, "orders", "customer_id, n", (0..900).map(|i| format!("({}, {i})", 1 + r.below(120))).collect());
    ins(&mut db, "line", "orders_id, qty, note", (0..6000).map(|i| format!("({}, {}, 'l{i}')", 1 + r.below(900), r.below(9))).collect());
    ins(&mut db, "payment", "customer_id, amount", (0..700).map(|i| format!("({}, {i})", 1 + r.below(120))).collect());
    ins(&mut db, "tag", "orders_id, word", (0..1500).map(|i| format!("({}, 'w{}')", 1 + r.below(900), i % 7)).collect());
    // Every table with each of its owners' ids.
    let owners: [(&str, &[&str]); 6] = [
        ("line", &["region_id", "customer_id", "orders_id"]),
        ("tag", &["region_id", "customer_id", "orders_id"]),
        ("orders", &["region_id", "customer_id"]),
        ("payment", &["region_id", "customer_id"]),
        ("customer", &["region_id"]),
        ("region", &[]),
    ];
    let values = ["1", "3", "57", "120", "899", "99999", "0", "-1", "NULL", "18446744073709551616", "'3'", "3.0", "3.5", "'x'"];
    let read_of = |db: &mut Db, sql: &str| -> (u64, u64) {
        let lines = show(db.execute(&format!("EXPLAIN ANALYZE {sql}")).unwrap().rows());
        let nums: Vec<u64> = lines.last().unwrap().split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect();
        (nums[1], nums[2])
    };
    let check = |db: &mut Db, at: &str| {
        let mut n = 0;
        for (t, cols) in owners {
            for c in cols {
                for v in values {
                    for (sql, full) in [
                        (format!("SELECT * FROM {t} WHERE {c} = {v}"), format!("SELECT * FROM {t} WHERE {c} + 0 = {v}")),
                        (format!("SELECT * FROM {t} WHERE {v} = {c}"), format!("SELECT * FROM {t} WHERE {v} = {c} + 0")),
                        (format!("SELECT id FROM {t} WHERE {c} = {v} AND id % 3 = 1"), format!("SELECT id FROM {t} WHERE {c} + 0 = {v} AND id % 3 = 1")),
                    ] {
                        let (a, b) = (db.execute(&sql).map(|o| show(o.rows())).map_err(|e| e.to_string()), db.execute(&full).map(|o| show(o.rows())).map_err(|e| e.to_string()));
                        assert_eq!(a, b, "{at}: {sql}");
                        n += 1;
                    }
                }
                // Read only that owner's rows: as many as it has.
                for v in ["1", "3", "57"] {
                    // Rows, not COUNT(*): a count per owner comes from kept totals.
                    let sql = format!("SELECT id FROM {t} WHERE {c} = {v}");
                    let has: u64 = show(db.execute(&format!("SELECT COUNT(*) FROM {t} WHERE {c} + 0 = {v}")).unwrap().rows())[0].parse().unwrap();
                    let (read, bound) = read_of(db, &sql);
                    assert_eq!(read, has, "{at}: {sql} reads only the rows it finds");
                    assert!(read <= bound, "{at}: {sql}: read {read}, worked out at most {bound}");
                    let plan = show(db.execute(&format!("EXPLAIN {sql}")).unwrap().rows()).join(" ");
                    let owner = &c[..c.len() - 3];
                    assert!(plan.contains(&format!("the rows of one {owner}, stored together")), "{at}: {sql}: {plan}");
                }
            }
        }
        // Two owners fixed: the deeper one is read, and both must hold.
        for (cu, o) in [(3, 7), (57, 400), (1, 1), (120, 899)] {
            let sql = format!("SELECT id FROM line WHERE customer_id = {cu} AND orders_id = {o}");
            let full = format!("SELECT id FROM line WHERE customer_id + 0 = {cu} AND orders_id + 0 = {o}");
            assert_eq!(show(db.execute(&sql).unwrap().rows()), show(db.execute(&full).unwrap().rows()), "{at}: {sql}");
            assert!(show(db.execute(&format!("EXPLAIN {sql}")).unwrap().rows()).join(" ").contains("the rows of one orders"), "{at}: {sql}");
        }
        // Joins through a grandparent's id.
        for (sql, full) in [
            ("SELECT c.id, l.id, l.qty FROM customer c JOIN line l ON l.customer_id = c.id WHERE c.id IN (3, 57, 99999)", "SELECT c.id, l.id, l.qty FROM customer c JOIN line l ON l.customer_id + 0 = c.id WHERE c.id IN (3, 57, 99999)"),
            ("SELECT g.id, COUNT(*) FROM region g JOIN tag t ON t.region_id = g.id GROUP BY g.id", "SELECT g.id, COUNT(*) FROM region g JOIN tag t ON t.region_id + 0 = g.id GROUP BY g.id"),
            ("SELECT c.id, p.amount FROM customer c LEFT JOIN payment p ON p.customer_id = c.id WHERE c.region_id = 2", "SELECT c.id, p.amount FROM customer c LEFT JOIN payment p ON p.customer_id + 0 = c.id WHERE c.region_id = 2"),
        ] {
            let mut a = show(db.execute(sql).unwrap().rows());
            let mut b = show(db.execute(full).unwrap().rows());
            a.sort();
            b.sort();
            assert_eq!(a, b, "{at}: {sql}");
            let (read, bound) = read_of(db, sql);
            assert!(read <= bound, "{at}: {sql}: read {read}, worked out at most {bound}");
        }
        assert!(show(db.execute("EXPLAIN SELECT c.id, l.id FROM customer c JOIN line l ON l.customer_id = c.id WHERE c.id = 3").unwrap().rows()).join(" ").contains("the right rows it owns"), "{at}: the join looks up by owner");
        n
    };
    let moves = |db: &mut Db, r: &mut Rng| {
        for _ in 0..60 {
            let s = match r.below(4) {
                0 => format!("UPDATE orders SET customer_id = {} WHERE id = {}", 1 + r.below(120), 1 + r.below(900)),
                1 => format!("UPDATE customer SET region_id = {} WHERE id = {}", 1 + r.below(6), 1 + r.below(120)),
                2 => format!("DELETE FROM line WHERE id = {}", 1 + r.below(6000)),
                _ => format!("INSERT INTO line (orders_id, qty, note) VALUES ({}, 4, 'new')", 1 + r.below(900)),
            };
            db.execute(&s).unwrap();
        }
    };
    let n = check(&mut db, "in memory");
    moves(&mut db, &mut r);
    check(&mut db, "in memory, after moves");
    db.checkpoint().unwrap();
    drop(db);
    let mut db = open(&dir, 1 << 20, 0);
    check(&mut db, "from pages");
    moves(&mut db, &mut r);
    check(&mut db, "from pages, with moves on top");
    assert_eq!(n, 11 * 14 * 3, "every table, owner, value and form");
}

/// A checkpoint after a few changes writes the blocks those changes fall
/// in, the tail block and a header copy, and keeps every other block where
/// it was. The cache keeps the blocks it holds. What it replaced is used
/// again by the next, so changing every row over and over doesn't make the
/// file grow. A small file most of which is free is written afresh.
#[test]
fn a_checkpoint_writes_only_the_blocks_that_changed() {
    let dir = Dir::new("adding");
    let mut db = warehouse(&dir);
    let first = db.checkpoint().unwrap();
    assert!(first.written.fresh && first.dead_pages == 0, "{first:?}");
    let blocks = first.written.blocks;
    // One customer's lines change. Another customer's lines are read now,
    // so their blocks are in the cache.
    let other = "SELECT id, qty, note FROM line WHERE customer_id = 57";
    db.execute("UPDATE line SET qty = qty + 1 WHERE customer_id = 3").unwrap();
    db.execute("INSERT INTO payment (customer_id, amount) VALUES (3, 1)").unwrap();
    let want: Vec<Vec<String>> = everything6().iter().map(|q| show(db.execute(q).unwrap().rows())).collect();
    let want_other = show(db.execute(other).unwrap().rows());
    let c = db.checkpoint().unwrap();
    assert!(!c.written.fresh, "{c:?}");
    // Customer 3's rows sit in one or two blocks, their totals in a few,
    // the new payment's id in one; then the list of each run changed (rows,
    // totals, payment ids) and the tail block. The ids of the lines changed
    // are written again with the same keys: their blocks are kept.
    assert!(c.written.blocks <= 11, "{c:?}");
    assert!(c.written.kept + 20 >= blocks, "{c:?}, the fresh file had {blocks} blocks");
    assert!(c.bytes > first.bytes && c.bytes < first.bytes + 40 * 16384, "{c:?} after {first:?}");
    assert!(c.dead_pages > 0 && c.dead_pages < 20, "{c:?}");
    assert_eq!(db.changed(), 0);
    // Blocks that didn't change are still in the cache.
    let before = db.cache_use().unwrap().misses;
    assert_eq!(show(db.execute(other).unwrap().rows()), want_other);
    assert_eq!(db.cache_use().unwrap().misses, before, "the cache kept the blocks that didn't change");
    for (q, w) in everything6().iter().zip(&want) {
        assert_eq!(&show(db.execute(q).unwrap().rows()), w, "after the checkpoint: {q}");
    }
    drop(db);
    let mut db = open(&dir, 1 << 20, 0);
    assert!(db.page_note().is_none(), "{:?}", db.page_note());
    assert_eq!(db.replayed(), 0);
    for (q, w) in everything6().iter().zip(&want) {
        assert_eq!(&show(db.execute(q).unwrap().rows()), w, "reopened: {q}");
    }
    let mut sizes = Vec::new();
    for round in 0..8 {
        db.execute("UPDATE line SET qty = qty + 1 WHERE id > 0").unwrap();
        let c = db.checkpoint().unwrap();
        assert!(!c.written.fresh && c.written.pages > c.live_pages / 4, "round {round}: {c:?}");
        sizes.push(c.bytes);
    }
    assert!(sizes[7] <= sizes[1] + 4 * 16384 && sizes[7] < 3 * first.bytes, "the file stops growing: {sizes:?}, from {}", first.bytes);
    db.execute("DELETE FROM line WHERE id > 100").unwrap();
    let c = db.checkpoint().unwrap();
    assert!(!c.written.fresh && c.dead_pages > c.live_pages, "{c:?}");
    let c = db.checkpoint().unwrap();
    assert!(c.written.fresh && c.dead_pages == 0 && c.bytes < first.bytes / 2, "{c:?}");
    let want: Vec<Vec<String>> = everything6().iter().map(|q| show(db.execute(q).unwrap().rows())).collect();
    drop(db);
    let mut db = open(&dir, 1 << 20, 0);
    assert_eq!(db.replayed(), 0);
    for (q, w) in everything6().iter().zip(&want) {
        assert_eq!(&show(db.execute(q).unwrap().rows()), w, "after the fresh file: {q}");
    }
}

fn everything6() -> Vec<String> {
    ["region", "customer", "orders", "line", "payment", "tag"].iter().map(|t| format!("SELECT * FROM {t}")).collect()
}

/// The header copy a checkpoint wrote: the one of pages 0 and 1 that changed.
fn written_slot(before: &[u8], after: &[u8]) -> usize {
    let changed: Vec<usize> = (0..2).filter(|s| before[s * 16384..(s + 1) * 16384] != after[s * 16384..(s + 1) * 16384]).collect();
    assert_eq!(changed.len(), 1, "one header copy is written");
    changed[0]
}

/// A crash while a checkpoint adds to the file: before the new header copy
/// is written, part way through writing it, or with it damaged later. The
/// other copy names the checkpoint before, still whole, and the log after it
/// is replayed. With both copies bad the file is set aside.
#[test]
fn a_crash_while_adding_to_the_page_file() {
    type Hurt = Box<dyn Fn(&mut Vec<u8>, &[u8], usize)>;
    let cases: Vec<(&str, Hurt, bool)> = vec![
        // The blocks and the tail are on disk, the header copy isn't.
        ("before the header copy", Box::new(|b: &mut Vec<u8>, old: &[u8], s: usize| b[s * 16384..(s + 1) * 16384].copy_from_slice(&old[s * 16384..(s + 1) * 16384])), true),
        ("half the header copy", Box::new(|b: &mut Vec<u8>, old: &[u8], s: usize| b[s * 16384 + 40..(s + 1) * 16384].copy_from_slice(&old[s * 16384 + 40..(s + 1) * 16384])), true),
        ("the new copy damaged", Box::new(|b: &mut Vec<u8>, _: &[u8], s: usize| b[s * 16384 + 30] ^= 0x40), true),
        ("both copies damaged", Box::new(|b: &mut Vec<u8>, _: &[u8], s: usize| {
            b[s * 16384 + 30] ^= 0x40;
            b[(1 - s) * 16384 + 30] ^= 0x40;
        }), false),
    ];
    for (what, hurt, used) in cases {
        for adds in [1, 2] {
            let dir = Dir::new("crash-add");
            let mut p = shop(&dir);
            p.checkpoint().unwrap();
            // A second adding checkpoint writes copy A again, over the first file's.
            for i in 1..adds {
                p.execute(&format!("UPDATE orders SET total = {i} WHERE id = 5")).unwrap();
                assert!(!p.checkpoint().unwrap().written.fresh);
            }
            let old = std::fs::read(dir.pages()).unwrap();
            for i in 0..20 {
                p.execute(&format!("UPDATE orders SET total = total + 1 WHERE customer_id = {}", 1 + i)).unwrap();
            }
            p.execute("INSERT INTO customer (name, secret) VALUES ('late', 'y')").unwrap();
            assert!(!p.checkpoint().unwrap().written.fresh, "{what}");
            p.execute("INSERT INTO customer (name, secret) VALUES ('after', 'z')").unwrap();
            let want = dump(&mut p);
            drop(p);
            let mut b = std::fs::read(dir.pages()).unwrap();
            assert!(b.len() > old.len(), "{what}: the checkpoint added pages");
            let slot = written_slot(&old, &b);
            assert_eq!(slot, adds % 2, "{what}: the copy not in use is written");
            hurt(&mut b, &old, slot);
            std::fs::write(dir.pages(), &b).unwrap();
            let mut p = open(&dir, 1 << 20, 0);
            if used {
                assert!(p.page_note().is_none(), "{what}: {:?}", p.page_note());
                assert_eq!(p.replayed(), 22, "{what}: the log after the checkpoint before is replayed");
            } else {
                assert!(p.page_note().is_some_and(|n| n.contains("set-aside")), "{what}: {:?}", p.page_note());
                // The schema and 600 inserts, the updates between checkpoints, the 22 after.
                assert_eq!(p.replayed(), 602 + adds as u64 - 1 + 22, "{what}");
            }
            assert_eq!(dump(&mut p), want, "{what}");
            // The next checkpoint writes over the pages no header names.
            p.checkpoint().unwrap();
            p.execute("INSERT INTO customer (name, secret) VALUES ('last', 'w')").unwrap();
            let want = dump(&mut p);
            drop(p);
            let mut p = open(&dir, 1 << 20, 0);
            assert!(p.page_note().is_none(), "{what}: {:?}", p.page_note());
            assert_eq!(p.replayed(), 1, "{what}");
            assert_eq!(dump(&mut p), want, "{what}");
        }
    }
}

/// Pages past the tail block in use, left by a checkpoint that never wrote
/// its header copy, are ignored, and the next checkpoint writes over them.
#[test]
fn pages_no_header_names_are_ignored_then_written_over() {
    let dir = Dir::new("leftover");
    let mut p = shop(&dir);
    p.checkpoint().unwrap();
    p.execute("UPDATE orders SET total = 1 WHERE id = 9").unwrap();
    let want = dump(&mut p);
    drop(p);
    let size = std::fs::metadata(dir.pages()).unwrap().len();
    let mut b = std::fs::read(dir.pages()).unwrap();
    // More pages than the next checkpoint writes, so that writing over them
    // can't by itself hide pages that were left in place.
    b.extend(vec![0x5au8; 16384 * 50]);
    std::fs::write(dir.pages(), &b).unwrap();
    let mut p = open(&dir, 1 << 20, 0);
    assert!(p.page_note().is_none(), "{:?}", p.page_note());
    assert_eq!(p.replayed(), 1);
    assert_eq!(dump(&mut p), want);
    let c = p.checkpoint().unwrap();
    assert!(!c.written.fresh);
    assert!(c.written.pages < 50, "{c:?}");
    assert_eq!(c.bytes, size + c.written.pages.saturating_sub(1) * 16384, "{c:?}: written from where the file in use ended");
    // The file on disk, not only what the engine says of it, ends there: the
    // pages no header named are gone.
    assert_eq!(std::fs::metadata(dir.pages()).unwrap().len(), c.bytes, "{c:?}");
    drop(p);
    let mut p = open(&dir, 1 << 20, 0);
    assert_eq!(p.replayed(), 0);
    assert_eq!(dump(&mut p), want);
}

/// A row changed in place records only what changed: a column in no index
/// and no link leaves the row's id, its index entries and its link counts
/// alone. An indexed value or a link that changes moves its entries, and
/// the answers read through them, after a restart, are the new ones.
#[test]
fn a_row_changed_in_place_touches_only_what_changed() {
    let dir = Dir::new("inplace");
    let mut db = open(&dir, 1 << 20, 0);
    db.execute_all("CREATE TABLE product (name TEXT); CREATE TABLE item ALSO product (note TEXT, code TEXT, d DOUBLE, INDEX by_code (code), INDEX by_d (d))").unwrap();
    db.execute("INSERT INTO product (name) VALUES ('p'), ('q')").unwrap();
    for i in 0..200 {
        db.execute(&format!("INSERT INTO item (product_id, note, code, d) VALUES (1, 'n', 'c{i}', 0.0)")).unwrap();
    }
    db.checkpoint().unwrap();
    let changed = |db: &mut Db, s: &str| {
        db.execute(s).unwrap();
        let n = db.changed();
        db.checkpoint().unwrap();
        n
    };
    // The row and its table's total, written again: no id, index entry or link count.
    assert_eq!(changed(&mut db, "UPDATE item SET note = 'm' WHERE id = 7"), 2);
    // A new code: its index entry goes and comes back elsewhere.
    assert_eq!(changed(&mut db, "UPDATE item SET code = 'z' WHERE id = 7"), 4);
    // Another product: the two link counts change, and the entry of the
    // index every ALSO column gets moves.
    assert_eq!(changed(&mut db, "UPDATE item SET product_id = 2 WHERE id = 7"), 6);
    // A number in the other index.
    assert_eq!(changed(&mut db, "UPDATE item SET d = 2.5 WHERE id = 7"), 4);
    let want = answer(&mut db, "SELECT id, product_id, note, code, d FROM item WHERE id = 7").unwrap();
    assert_eq!(want, vec!["7|2|m|z|2.5"]);
    drop(db);
    let mut db = open(&dir, 1 << 20, 0);
    assert_eq!(answer(&mut db, "SELECT id, product_id, note, code, d FROM item WHERE id = 7").unwrap(), want);
    assert_eq!(answer(&mut db, "SELECT id FROM item WHERE code = 'z'").unwrap(), vec!["7"]);
    assert_eq!(answer(&mut db, "SELECT COUNT(*) FROM item WHERE d = 0").unwrap(), vec!["199"]);
    assert_eq!(answer(&mut db, "SELECT id FROM item WHERE d = 2.5").unwrap(), vec!["7"]);
    assert_eq!(answer(&mut db, "SELECT id FROM item WHERE product_id = 2").unwrap(), vec!["7"]);
    assert!(db.execute("DELETE FROM product WHERE id = 2").is_err(), "item 7 links to product 2");
}

/// Many keys looked up at once give what each gives alone: those of no row,
/// before, between and after the others, give nothing.
#[test]
fn many_at_once_are_the_same_as_one_by_one() {
    use beenga_engine::pages::{Keys, Opened};
    use beenga_engine::store::Base;
    use catalog::{Key, Row};
    let dir = Dir::new("many-at-once");
    let mut db = open(&dir, 1 << 20, 0);
    db.execute("CREATE TABLE t (n INT NOT NULL, c TEXT)").unwrap();
    for i in 0..30 {
        let l: Vec<String> = (0..100).map(|j| format!("({}, '{}')", i * 100 + j, "c".repeat(60))).collect();
        db.execute(&format!("INSERT INTO t (n, c) VALUES {}", l.join(", "))).unwrap();
    }
    db.execute("DELETE FROM t WHERE id % 4 = 0 OR id < 3").unwrap();
    db.execute("CHECKPOINT").unwrap();
    drop(db);
    let run = Opened::open(&dir.pages(), &Keys::plain(), 1 << 20, 0).unwrap().take::<Key, Row>("rows").unwrap();
    let tag = run.range(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded).next().unwrap().0.last().unwrap().0;
    let (mut r, mut there, mut not) = (Rng(77), 0, 0);
    for n in [0usize, 1, 15, 16, 17, 40, 200] {
        let keys: Vec<Key> = (0..n).map(|i| Key::from([(if i % 9 == 8 { tag + 1 } else { tag }, r.below(3100))])).collect();
        let mut got: Vec<Option<Row>> = vec![None; n];
        run.each_of(&keys, &mut |i, v| assert!(got[i].replace(v.clone()).is_none(), "{i} twice"));
        for (k, g) in keys.iter().zip(got) {
            assert_eq!(g, run.get(k), "{k:?} of {n}");
            if g.is_some() { there += 1 } else { not += 1 }
        }
    }
    assert!(there > 100 && not > 50, "{there} there, {not} not");
}

/// Two tables in the same one have keys as long as each other's, side by side
/// in the page file. An index made for one, read in key order, has none of the
/// other's rows.
#[test]
fn an_index_made_from_pages_is_of_its_own_table() {
    let dir = Dir::new("side");
    {
        let mut d = open(&dir, 1 << 20, 0);
        d.execute_all("CREATE TABLE g (x INT); CREATE TABLE a IN g (n INT); CREATE TABLE b IN g (n INT); INSERT INTO g VALUES (1), (2)").unwrap();
        for t in ["a", "b"] {
            let from = if t == "a" { 0 } else { 1000 };
            let vals: Vec<String> = (0..60).map(|i| format!("({}, {})", i % 2 + 1, from + i)).collect();
            d.execute(&format!("INSERT INTO {t} (g_id, n) VALUES {}", vals.join(", "))).unwrap();
        }
        d.checkpoint().unwrap();
    }
    let mut d = open(&dir, 1 << 20, 0);
    d.execute("CREATE UNIQUE INDEX by_n ON a (n)").unwrap();
    d.check_indexes().unwrap();
    assert_eq!(answer(&mut d, "SELECT n FROM a WHERE n >= 58 ORDER BY n").unwrap(), ["58", "59"]);
}
