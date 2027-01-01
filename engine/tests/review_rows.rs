use beenga_engine::db::{Db, Paging};
use beenga_engine::log::{Disk, Flush};
use std::path::{Path, PathBuf};

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("review-rows-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Dir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}
fn open(p: &Path) -> Result<Db, String> {
    Db::open_paged(Paging { every: 0, part: 1, ..Paging::new(p.join("data.pages")) },
        |_| Ok(Box::new(Disk::open(&p.join("data"), Flush::System)?)))
        .map(|x| x.0).map_err(|e| e.to_string())
}

#[test]
fn retried_background_checkpoint_needs_no_archive() {
    let dir = Dir::new("retry");
    let p = &dir.0;
    let mut db = open(p).unwrap();
    db.execute("CREATE TABLE t (s TEXT)").unwrap();
    db.execute(&format!("INSERT INTO t (s) VALUES ('{}')", "a".repeat(2000))).unwrap();
    std::fs::create_dir_all(p.join("data.pages/in-the-way")).unwrap();
    let mut job = db.begin_checkpoint().unwrap();
    job.write();
    assert!(db.finish_checkpoint(&mut job).is_err());
    db.execute(&format!("INSERT INTO t (s) VALUES ('{}')", "b".repeat(2000))).unwrap();
    std::fs::remove_dir_all(p.join("data.pages")).unwrap();
    let mut job = db.begin_checkpoint().unwrap();
    job.write();
    db.finish_checkpoint(&mut job).unwrap();
    drop(job);
    drop(db);
    // Moving archives away is supported once a good checkpoint exists.
    std::fs::rename(p.join("data.parts"), p.join("archived-parts")).unwrap();
    let mut reopened = open(p).unwrap_or_else(|e| panic!("successful checkpoint still needs an archive: {e}"));
    assert_eq!(reopened.execute("SELECT COUNT(*) FROM t").unwrap().rows()[0][0].to_string(), "2");
}

fn swapped_parts(pages: bool) {
        let dir = Dir::new(if pages { "swap-pages" } else { "swap-no-pages" });
        let p = &dir.0;
        let mut db = open(p).unwrap();
        db.execute("CREATE TABLE t (s TEXT)").unwrap();
        db.execute(&format!("INSERT INTO t (s) VALUES ('{}')", "a".repeat(2000))).unwrap();
        db.checkpoint().unwrap();
        db.execute("INSERT INTO t (s) VALUES ('safe-after-cut')").unwrap();
        drop(db);
        let old = p.join("data.parts/00000000000000000000");
        std::fs::rename(p.join("data"), p.join("swap")).unwrap();
        std::fs::rename(&old, p.join("data")).unwrap();
        std::fs::rename(p.join("swap"), &old).unwrap();
        if !pages { std::fs::remove_file(p.join("data.pages")).unwrap(); }
        match open(p) {
            Err(_) => (),
            Ok(mut db) => {
                let count = db.execute("SELECT COUNT(*) FROM t").unwrap().rows()[0][0].to_string();
                panic!("swapped newest part accepted (pages={pages}): recovered {count} rows, but 2 were committed");
            }
        }
}

#[test]
fn swapping_current_and_archived_part_is_refused_with_pages() { swapped_parts(true); }

#[test]
fn swapping_current_and_archived_part_is_refused_without_pages() { swapped_parts(false); }
