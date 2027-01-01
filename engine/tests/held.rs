//! What an index holds answers a query that reads nothing else, and a count
//! of whole runs of it reads no values at all: the same as from the rows.
use beenga_engine::db::{Error, Paging};
use beenga_engine::sql::shaped;
use beenga_engine::{log::Disk, Db, Flush};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn run(d: &mut Db, c: u64, sql: &str) -> Result<Vec<String>, Error> {
    let o = match shaped(sql) {
        Some(s) => d.run_kept(c, s.stmt, false, Some(&s.fill)),
        None => d.run_as(c, beenga_engine::sql::parse(sql).unwrap().remove(0), false),
    }?;
    Ok(o.rows().iter().map(|r| format!("{r:?}")).collect())
}

#[track_caller]
fn both(d: &mut Db, e: &mut Db, sql: &str) {
    let (mut a, mut b) = (run(d, 1, sql), run(e, 1, sql));
    // Asked for in no order, rows may come in any.
    if !sql.contains("ORDER BY") {
        a.iter_mut().chain(&mut b).for_each(|l| l.sort());
    }
    assert_eq!(format!("{a:?}"), format!("{b:?}"), "{sql}");
}

const COLS: &str = "k INT, u INT UNSIGNED, big BIGINT, m DECIMAL(8,2), f DOUBLE, s VARCHAR(10), day DATE, at TIMESTAMP, ok BOOL";
/// Each column with some of its values, NULL among them, and some it can't hold.
const VALUES: [(&str, &[&str]); 9] = [
    ("k", &["NULL", "-3", "-1", "0", "1", "2", "3", "7", "2147483647", "2.5", "'2'", "3000000000"]),
    ("u", &["NULL", "0", "1", "2", "5", "4294967295", "-1"]),
    ("big", &["NULL", "-9223372036854775808", "9223372036854775807", "0", "1", "2"]),
    ("m", &["NULL", "0", "1.5", "1.50", "-2.25", "7"]),
    ("f", &["NULL", "0", "-0.0", "1.5", "2"]),
    ("s", &["NULL", "'a'", "'A'", "'b'", "'a '", "''"]),
    ("day", &["NULL", "'2026-01-01'", "'2026-12-27'"]),
    ("at", &["NULL", "'2026-01-01 00:00:00'", "'2026-01-01 10:00:00.5'"]),
    ("ok", &["NULL", "TRUE", "FALSE"]),
];

fn value(r: &mut Rng, c: usize) -> &'static str {
    let l = VALUES[c].1;
    l[r.below(l.len() as u64) as usize]
}

fn condition(r: &mut Rng, c: usize) -> String {
    let n = VALUES[c].0;
    let one = |r: &mut Rng| match r.below(6) {
        0 => format!("{n} = {}", value(r, c)),
        1 | 2 => format!("{n} BETWEEN {} AND {}", value(r, c), value(r, c)),
        3 => format!("{n} IN ({}, {}, {})", value(r, c), value(r, c), value(r, c)),
        4 => format!("{n} >= {}", value(r, c)),
        _ => format!("{n} <= {}", value(r, c)),
    };
    let l: Vec<String> = (0..1 + r.below(3)).map(|_| one(r)).collect();
    let mut w = l.join(" OR ");
    if r.below(5) == 0 {
        w = format!("({w}) AND id > 3");
    }
    w
}

fn table(d: &mut Db, inside: bool, indexed: bool) {
    let t = if inside { format!("CREATE TABLE t IN top ({COLS})") } else { format!("CREATE TABLE t ({COLS})") };
    d.execute("CREATE TABLE top (n INT)").unwrap();
    d.execute("INSERT INTO top (n) VALUES (1), (2)").unwrap();
    d.execute(&t).unwrap();
    if indexed {
        for (n, _) in VALUES {
            d.execute(&format!("CREATE INDEX i_{n} ON t ({n})")).unwrap();
        }
        d.execute("CREATE INDEX two ON t (k, day)").unwrap();
    }
}

fn runs(inside: bool, on_disk: bool, seed: u64) -> (u64, u64) {
    let mut r = Rng(seed * 0x9E37_79B9 + 1);
    let dir = std::env::temp_dir().join(format!("beenga-held-{}-{seed}-{inside}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    let mut d = if on_disk { Db::open_paged(Paging { cache: 1 << 20, every: 50, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0 } else { Db::in_memory() };
    let mut e = Db::in_memory();
    table(&mut d, inside, true);
    table(&mut e, inside, false);
    let (mut asked, mut found) = (0, 0);
    let (mut open, mut bulk_open) = (false, false);
    for _ in 0..400 {
        let c = r.below(9) as usize;
        let n = VALUES[c].0;
        let change = match r.below(12) {
            0..=3 => {
                let vals: Vec<&str> = (0..9).map(|c| value(&mut r, c)).collect();
                let (o, v) = if inside { ("top_id, ", format!("{}, ", 1 + r.below(2))) } else { ("", String::new()) };
                Some(format!("INSERT INTO t ({o}k, u, big, m, f, s, day, at, ok) VALUES ({v}{})", vals.join(", ")))
            }
            4 => Some(format!("UPDATE t SET {n} = {} WHERE id = {}", value(&mut r, c), 1 + r.below(60))),
            5 if r.below(3) == 0 => Some(format!("DELETE FROM t WHERE id = {}", 1 + r.below(60))),
            6 if r.below(3) == 0 => Some("UPDATE t SET k = k + 1".to_string()),
            _ => None,
        };
        if let Some(s) = change {
            // Another's, left open for a while: reads take it away again.
            if on_disk && !open && r.below(6) == 0 {
                run(&mut d, 2, "BEGIN").unwrap();
                let _ = run(&mut d, 2, &s);
                open = true;
                bulk_open = s.ends_with("k + 1");
                continue;
            }
            if open {
                run(&mut d, 2, "ROLLBACK").unwrap();
                (open, bulk_open) = (false, false);
            }
            both(&mut d, &mut e, &s);
            continue;
        }
        let w = condition(&mut r, c);
        for q in [
            format!("SELECT COUNT({n}) FROM t WHERE {w}"),
            format!("SELECT COUNT(*) + 1, COUNT({n}) FROM t WHERE {w} HAVING COUNT(*) > 0"),
            format!("SELECT COUNT(DISTINCT {n}), COUNT(id), MIN({n}) FROM t WHERE {w}"),
            format!("SELECT id, {n} FROM t WHERE {w} ORDER BY id"),
            format!("SELECT k, day, COUNT(*) FROM t WHERE {} GROUP BY k, day ORDER BY k, day", condition(&mut r, 0)),
            format!("SELECT {n}, id FROM t WHERE {w} ORDER BY {n} DESC, id LIMIT 3"),
            format!("SELECT s, m, {n} FROM t WHERE {w} ORDER BY id"),
            format!("SELECT COUNT(DISTINCT {n}) FROM t WHERE {w}"),
            format!("SELECT COUNT({}) FROM t WHERE {w}", VALUES[r.below(9) as usize].0),
            format!("SELECT id, {n} FROM t WHERE {w}"),
            format!("SELECT COUNT(*) FROM t WHERE ({n} = {} AND id > 9) OR {n} IN ({}, {})", value(&mut r, c), value(&mut r, c), value(&mut r, c)),
            format!("SELECT x.n, (SELECT COUNT(*) FROM t WHERE t.k BETWEEN x.n AND x.n + 2 OR t.k IN (x.n, 7)) FROM top x ORDER BY x.n"),
            format!("SELECT x.id, (SELECT COUNT(t.{n}) FROM t WHERE t.{n} = x.{n}), (SELECT SUM(t.k) FROM t WHERE t.k IN (x.k, x.u)) FROM t x WHERE x.id < 9 ORDER BY x.id"),
            format!("SELECT COUNT(*), (SELECT COUNT(*) FROM t WHERE {w}) FROM t x WHERE {w}"),
        ] {
            // Beside a bulk change that isn't committed a read waits.
            if bulk_open && matches!(run(&mut d, 1, &q), Err(Error::Blocked(_))) {
                d.stop_waiting(1);
                continue;
            }
            both(&mut d, &mut e, &q);
            asked += 1;
            found += run(&mut e, 1, &q).map_or(0, |l| l.len() as u64);
        }
    }
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
    (asked, found)
}

/// After a bulk change the index is brought up to date before it is counted.
#[test]
fn a_count_after_a_bulk_change() {
    let mut d = Db::in_memory();
    d.execute("CREATE TABLE t (k INT)").unwrap();
    let l: Vec<String> = (0..500).map(|i| format!("({})", i % 10)).collect();
    d.execute(&format!("INSERT INTO t (k) VALUES {}", l.join(","))).unwrap();
    d.execute("CREATE INDEX k ON t (k)").unwrap();
    for (n, want) in [(1, 50), (2, 0)] {
        d.execute("UPDATE t SET k = k + 100").unwrap();
        assert!(d.bulk_rules() > 0);
        let sql = "SELECT COUNT(*) FROM t WHERE k BETWEEN 105 AND 105";
        assert_eq!(run(&mut d, 1, sql).unwrap(), [format!("[Int({want})]")], "{n}");
    }
}

/// Equal but not the same: what is given is what is stored.
#[test]
fn a_value_changed_to_one_equal_to_it() {
    for (ty, one, other) in [("VARCHAR(5)", "'a'", "'A'"), ("VARCHAR(5)", "'a'", "'a '"), ("DOUBLE", "0", "-0e0"), ("DOUBLE", "0", "0e0 * -1"), ("DECIMAL(6,2)", "1.5", "1.50"), ("INT", "1", "1")] {
        let (mut d, mut e) = (Db::in_memory(), Db::in_memory());
        for x in [&mut d, &mut e] {
            x.execute(&format!("CREATE TABLE t (v {ty}, n INT)")).unwrap();
            x.execute(&format!("INSERT INTO t (v, n) VALUES ({one}, 1), ({other}, 2)")).unwrap();
        }
        d.execute("CREATE INDEX v ON t (v)").unwrap();
        for s in [format!("UPDATE t SET v = {other} WHERE id = 1"), format!("UPDATE t SET v = {one} WHERE id = 2")] {
            both(&mut d, &mut e, &s);
            both(&mut d, &mut e, &format!("SELECT id, v FROM t WHERE v IN ({one}, {other})"));
            both(&mut d, &mut e, &format!("SELECT id, v FROM t WHERE v = {one}"));
        }
    }
}

#[test]
fn an_index_answers_as_the_rows_do() {
    let all: Vec<(u64, u64)> = std::thread::scope(|s| {
        let ts: Vec<_> = (0..4u64).map(|t| s.spawn(move || (0..5).map(|i| runs(t % 2 == 0, t < 2, 1 + t * 50 + i)).collect::<Vec<_>>())).collect();
        ts.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    let (asked, found) = all.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
    println!("{asked} questions, {found} rows");
    assert!(asked > 20_000 && found > 50_000, "{asked} {found}");
}
