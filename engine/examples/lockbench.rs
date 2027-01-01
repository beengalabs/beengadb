//! Where a statement's time goes, without the network: single statements (four
//! adds of 1 to a member's points, then one read of a team's total) run
//! straight on the engine, by 1 to 16 threads sharing it the way the server's
//! connections do. Then the same with nine reads in ten, and with reads alone.
//!
//! Statements are read through their shapes, as the server reads them, so the
//! plan kept for a shape is used. LOCKBENCH_PLAIN=1 reads and plans each one
//! as it comes, for comparing. LOCKBENCH_MEM=1 runs the one-thread part with no log.
//!
//!   cargo run --release --example lockbench -- <temp dir> [seconds per cell] [statements on one thread]
use beenga_engine::db::{Conn, Db};
use beenga_engine::sql::{parse, shaped, Fill, Stmt};
use beenga_engine::Flush;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const TEAMS: u64 = 1000;
const PER: u64 = 100;

fn one(sql: &str, plain: bool) -> (Stmt, Option<Fill>) {
    match if plain { None } else { shaped(sql) } {
        Some(s) => (s.stmt, Some(s.fill)),
        None => (parse(sql).unwrap().remove(0), None),
    }
}

fn setup(db: &mut Db) {
    for s in ["CREATE TABLE league (name TEXT)", "CREATE TABLE team IN league (name TEXT)", "CREATE TABLE member IN team (points INT NOT NULL DEFAULT 0)"] {
        db.execute(s).unwrap();
    }
    db.execute("INSERT INTO league (name) VALUES ('l'),('l'),('l'),('l'),('l'),('l'),('l'),('l'),('l'),('l')").unwrap();
    let teams: Vec<String> = (1..=TEAMS).map(|t| format!("({}, 't')", 1 + (t - 1) / (TEAMS / 10))).collect();
    db.execute(&format!("INSERT INTO team (league_id, name) VALUES {}", teams.join(","))).unwrap();
    for t0 in (1..=TEAMS).step_by(10) {
        let rows: Vec<String> = (t0..t0 + 10).flat_map(|t| (0..PER).map(move |_| format!("({t}, 0)"))).collect();
        db.execute(&format!("INSERT INTO member (team_id, points) VALUES {}", rows.join(","))).unwrap();
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn text(n: u64, r: &mut Rng) -> String {
    let m = 1 + r.next() % (TEAMS * PER);
    if n % 5 == 4 {
        format!("SELECT SUM(points) FROM member WHERE team_id = {}", (m - 1) / PER + 1)
    } else {
        format!("UPDATE member SET points = points + 1 WHERE id = {m}")
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = std::path::PathBuf::from(args.get(1).expect("a temp dir"));
    let secs: f64 = args.get(2).map_or(2.0, |s| s.parse().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lockbench.data");
    let _ = std::fs::remove_file(&path);
    let plain = std::env::var("LOCKBENCH_PLAIN").is_ok();
    // LOCKBENCH_MEM=1: no log at all, so the one-thread times are the engine's
    // own and not the system's write. The threads part needs the log, and is left out.
    let mem = std::env::var("LOCKBENCH_MEM").is_ok();
    let mut db = if mem { Db::in_memory() } else { Db::open(&path, Flush::Never).unwrap().0 };
    setup(&mut db);

    // One thread, each part timed by itself.
    let mut r = Rng(0x9e3779b97f4a7c15);
    let n: u64 = args.get(3).map_or(200_000, |s| s.parse().unwrap());
    let texts: Vec<String> = (0..n).map(|i| text(i, &mut r)).collect();
    let t = Instant::now();
    let stmts: Vec<(Stmt, Option<Fill>)> = texts.iter().map(|s| one(s, plain)).collect();
    let parse_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
    let t = Instant::now();
    for (s, _) in &stmts {
        std::hint::black_box(db.touches(s));
    }
    let touch_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
    let t = Instant::now();
    for (s, _) in &stmts {
        std::hint::black_box(s.clone());
    }
    let clone_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
    let (mut up, mut sel, mut nu, mut ns) = (Duration::ZERO, Duration::ZERO, 0u64, 0u64);
    for (i, (s, f)) in stmts.into_iter().enumerate() {
        let t = Instant::now();
        db.run_kept(1, s, false, f.as_ref()).unwrap();
        if i % 5 == 4 {
            sel += t.elapsed();
            ns += 1;
        } else {
            up += t.elapsed();
            nu += 1;
        }
    }
    let (kept, not) = db.kept_plans();
    println!("{}: {kept} shapes with a plan kept, {not} without", if plain { "each statement read and planned as it comes" } else { "statements read through their shapes" });
    println!("one thread, microseconds a statement: parse {parse_us:.2}, touches {touch_us:.2}, clone {clone_us:.2}, UPDATE {:.2}, SELECT SUM {:.2}", up.as_secs_f64() * 1e6 / nu as f64, sel.as_secs_f64() * 1e6 / ns as f64);

    if mem {
        return;
    }
    // Threads sharing the database as the server's connections do: plain
    // reads together, every other statement by itself, and the log written
    // after the database is let go, for all who wait together.
    let group = db.group_commit().expect("a file has a group");
    let db = Arc::new(RwLock::new(db));
    // Reads in every ten statements: 2 is mostly writes, 9 a page-serving app, 10 reads alone.
    for reads in [2u64, 9, 10] {
        for threads in [1u64, 2, 4, 8, 16] {
            let stop = Arc::new(AtomicBool::new(false));
            let done = Arc::new(AtomicU64::new(0));
            let hs: Vec<_> = (0..threads)
                .map(|i| {
                    let (db, stop, done, group) = (db.clone(), stop.clone(), done.clone(), group.clone());
                    std::thread::spawn(move || {
                        let mut r = Rng(0x9e3779b97f4a7c15 ^ (i + 1) * 7919);
                        let mut n = 0u64;
                        while !stop.load(Ordering::Relaxed) {
                            let m = 1 + r.next() % (TEAMS * PER);
                            let read = n % 10 < reads;
                            let (s, f) = one(&if read { format!("SELECT SUM(points) FROM member WHERE team_id = {}", (m - 1) / PER + 1) } else { format!("UPDATE member SET points = points + 1 WHERE id = {m}") }, plain);
                            let conn = 100 + i as Conn;
                            let shared = if read {
                                let g = db.read().unwrap();
                                std::hint::black_box(g.touches(&s));
                                g.read_kept(conn, &s, f.as_ref()).map(|r| r.unwrap())
                            } else {
                                None
                            };
                            if shared.is_none() {
                                let mut g = db.write().unwrap();
                                std::hint::black_box(g.touches(&s));
                                g.run_kept(conn, s, false, f.as_ref()).unwrap();
                                let upto = group.written();
                                drop(g);
                                group.wait(upto).unwrap();
                            }
                            n += 1;
                        }
                        done.fetch_add(n, Ordering::Relaxed);
                    })
                })
                .collect();
            let t = Instant::now();
            std::thread::sleep(Duration::from_secs_f64(secs));
            stop.store(true, Ordering::Relaxed);
            for h in hs {
                h.join().unwrap();
            }
            let n = done.load(Ordering::Relaxed);
            println!("{reads:>2} reads in 10, {threads:>2} threads: {:>8.0} statements a second", n as f64 / t.elapsed().as_secs_f64());
        }
    }
}

#[global_allocator]
static MEMORY: beenga_engine::alloc::Small = beenga_engine::alloc::Small;
