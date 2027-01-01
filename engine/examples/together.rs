//! Updates by id, as sysbench's oltp_update_index makes them, from 1 to 16
//! threads straight on the engine: each with the database to itself, then as
//! small writes that run together. TOGETHER_TX=1:
//! whole transactions as oltp_write_only makes them, counted as transactions.
//!   cargo run --release --example together -- <temp dir> [tables] [seconds a cell] [only this many threads, together]
use beenga_engine::db::Error;
use beenga_engine::sql::{parse, shaped};
use beenga_engine::turns::Turns;
use beenga_engine::{Db, Flush};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

const ROWS: u64 = 100_000;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = std::path::PathBuf::from(args.get(1).expect("a temp dir"));
    let tables: u64 = args.get(2).map_or(8, |s| s.parse().unwrap());
    let secs: f64 = args.get(3).map_or(1.0, |s| s.parse().unwrap());
    let tx = std::env::var("TOGETHER_TX").is_ok();
    let only: Option<u64> = args.get(4).map(|s| s.parse().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("together.data");
    let _ = std::fs::remove_file(&path);
    let mut db = Db::open(&path, Flush::Never).unwrap().0;
    let g = db.group_commit().expect("a file has a group");
    let (c, pad) = ("1234567890-".repeat(10), "0987654321-".repeat(5));
    for t in 1..=tables {
        db.execute(&format!("CREATE TABLE sbtest{t} (k INT NOT NULL DEFAULT 0, c CHAR(120) NOT NULL DEFAULT '', pad CHAR(60) NOT NULL DEFAULT '')")).unwrap();
        db.execute(&format!("CREATE INDEX k_{t} ON sbtest{t} (k)")).unwrap();
        for from in (0..ROWS).step_by(1000) {
            let rows: Vec<String> = (from..from + 1000).map(|i| format!("({}, '{c}', '{pad}')", i * 7919 % ROWS)).collect();
            db.execute(&format!("INSERT INTO sbtest{t} (k, c, pad) VALUES {}", rows.join(","))).unwrap();
        }
    }
    g.wait(g.written()).unwrap();
    let db = Turns::new(db);
    println!("{tables} tables of {ROWS} rows; {} a second, by threads", if tx { "transactions" } else { "updates" });
    for (name, together) in [("one at a time", false), ("together", true)] {
        if only.is_some() && !together {
            continue;
        }
        print!("{name:15}");
        for threads in only.map_or(vec![1, 2, 4, 8, 16], |n| vec![n]) {
            let (stop, done) = (AtomicBool::new(false), AtomicU64::new(0));
            let small = db.read().unwrap().small_made();
            std::thread::scope(|s| {
                for w in 0..threads {
                    let (db, g, stop, done) = (&db, &g, &stop, &done);
                    s.spawn(move || {
                        let (mut r, mut n) = (0x9e37_79b9_7f4a_7c15u64 ^ (w + 1) << 24, 0u64);
                        while !stop.load(Relaxed) {
                            r ^= r << 13;
                            r ^= r >> 7;
                            r ^= r << 17;
                            let run = |sql: &str| {
                                let (stmt, fill) = shaped(sql).map_or_else(|| (parse(sql).unwrap().remove(0), None), |x| (x.stmt, Some(x.fill)));
                                loop {
                                    let ran = if together { db.small().unwrap().small(w + 1, &stmt, fill.as_ref()) } else { None };
                                    match ran.unwrap_or_else(|| db.alone().unwrap().run_kept(w + 1, stmt.clone(), false, fill.as_ref())) {
                                        Ok(_) => return true,
                                        Err(Error::Blocked(_)) => std::thread::yield_now(),
                                        Err(Error::Deadlock) => return false,
                                        Err(e) => panic!("{sql}: {e:?}"),
                                    }
                                }
                            };
                            let (t, id) = (1 + (r >> 40) % tables, 1 + r % ROWS);
                            let add = format!("UPDATE sbtest{t} SET k=k+1 WHERE id={id}");
                            if tx {
                                let (b, d) = (1 + (r >> 20) % ROWS, 1 + (r >> 30) % ROWS);
                                let steps = [
                                    "BEGIN".to_string(),
                                    add,
                                    format!("UPDATE sbtest{t} SET c='{r:0120}' WHERE id={b}"),
                                    format!("DELETE FROM sbtest{t} WHERE id={d}"),
                                    format!("INSERT INTO sbtest{t} (id, k, c, pad) VALUES ({d}, {id}, '{r:0120}', '{r:060}')"),
                                    "COMMIT".to_string(),
                                ];
                                if !steps.iter().all(|s| run(s)) {
                                    continue;
                                }
                            } else {
                                run(&add);
                            }
                            n += 1;
                            // The log is written now and then, by whoever finds it full enough.
                            if n % 32 == 0 {
                                g.wait(g.written()).unwrap();
                            }
                        }
                        done.fetch_add(n, Relaxed);
                    });
                }
                std::thread::sleep(Duration::from_secs_f64(secs));
                stop.store(true, Relaxed);
            });
            let (done, small) = (done.into_inner(), db.read().unwrap().small_made() - small);
            print!("  {threads:>2}: {:>7.0} ({:>3.0}% small)", done as f64 / secs, 100.0 * small as f64 / (done * if tx { 6 } else { 1 }) as f64);
        }
        println!();
    }
    let d = db.read().unwrap();
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
    drop(d);
    drop(db);
    std::fs::remove_file(&path).unwrap();
}
