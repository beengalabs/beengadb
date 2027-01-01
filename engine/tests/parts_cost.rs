//! How long the database is held while its log is cut.
//! `cargo test --release --test parts_cost -- --ignored --nocapture`
use beenga_engine::db::{Db, Paging};
use beenga_engine::log::{Disk, Flush};

#[test]
#[ignore = "it measures"]
fn how_long_a_cut_holds_the_database() {
    for flush in [Flush::System, Flush::Drive] {
        for mb in [1usize, 64, 256] {
            for part in [0u64, 1] {
                let mut held = Vec::new();
                for _ in 0..5 {
                    let dir = std::env::temp_dir().join(format!("beenga-cost-{}", std::process::id()));
                    let _ = std::fs::remove_dir_all(&dir);
                    std::fs::create_dir_all(&dir).unwrap();
                    let log = dir.join("data");
                    let mut d = Db::open_paged(Paging { every: 0, part, ..Paging::new(dir.join("data.pages")) }, |_| Ok(Box::new(Disk::open(&log, flush)?))).unwrap().0;
                    let g = d.group_commit().unwrap();
                    d.execute("CREATE TABLE t (n INT NOT NULL, c TEXT)").unwrap();
                    let long = "x".repeat(1 << 20);
                    d.execute("INSERT INTO t (n, c) VALUES (1, '')").unwrap();
                    for _ in 0..mb {
                        d.execute(&format!("UPDATE t SET c = '{long}' WHERE id = 1")).unwrap();
                    }
                    d.execute("UPDATE t SET c = '' WHERE id = 1").unwrap();
                    g.wait(g.written()).unwrap();
                    let c = d.checkpoint().unwrap();
                    assert_eq!(dir.join("data.parts").exists(), part > 0);
                    held.push(c.held_ms);
                    drop(d);
                    std::fs::remove_dir_all(&dir).unwrap();
                }
                held.sort_by(f64::total_cmp);
                println!("{flush:?}, {mb} MB, {}: held {:.2} ms, at most {:.2}", if part > 0 { "cut" } else { "not cut" }, held[2], held[4]);
            }
        }
    }
}
