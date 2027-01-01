//! What loading costs the engine, by itself: reading the statements, putting
//! the rows in, making the index. sysbench's tables and its INSERTs of 2,500 rows.
//!   cargo run --release --features server --example loadbench -- <empty folder> [rounds]
use beenga_engine::{db::Db, log::Flush, sql};
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let rounds: u32 = a.get(2).map_or(1, |n| n.parse().unwrap());
    let mut x = 88172645463325252u64;
    let mut next = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
    let mut group = |n: usize| (0..n).map(|_| format!("{:011}", next() % 100_000_000_000)).collect::<Vec<_>>().join("-");
    let text: Vec<(String, String)> = (0..2000).map(|_| (group(10), group(5))).collect();
    let mut at = 0u64;
    let stmts: Vec<String> = (0..40)
        .map(|_| {
            let rows: Vec<String> = (0..2500).map(|_| { at += 1; let (c, p) = &text[(at % 2000) as usize]; format!("({}, '{c}', '{p}')", at.wrapping_mul(2654435761) % 100_000 + 1) }).collect();
            format!("INSERT INTO sbtest1(k, c, pad) VALUES{}", rows.join(","))
        })
        .collect();
    let mut db = Db::open(std::path::Path::new(&a[1]).join("data").as_path(), Flush::Never).unwrap().0;
    let (mut read, mut put, mut index) = (0.0, 0.0, 0.0);
    for _ in 0..rounds {
        for q in ["DROP TABLE IF EXISTS sbtest1".to_string(), "CREATE TABLE sbtest1(id INTEGER NOT NULL AUTO_INCREMENT, k INTEGER DEFAULT '0' NOT NULL, c CHAR(120) DEFAULT '' NOT NULL, pad CHAR(60) DEFAULT '' NOT NULL, PRIMARY KEY (id))".into()] {
            db.run(sql::parse(&q).unwrap().remove(0)).unwrap();
        }
        for q in &stmts {
            let s = Instant::now();
            let stmt = sql::parse(q).unwrap().remove(0);
            read += s.elapsed().as_secs_f64();
            let s = Instant::now();
            db.run(stmt).unwrap();
            put += s.elapsed().as_secs_f64();
        }
        let s = Instant::now();
        db.run(sql::parse("CREATE INDEX k_1 ON sbtest1(k)").unwrap().remove(0)).unwrap();
        index += s.elapsed().as_secs_f64();
    }
    let us = |s: f64| s * 1e6 / (rounds as f64 * 100_000.0);
    println!("microseconds a row: read {:.2}, put {:.2}, index {:.2}", us(read), us(put), us(index));
}
