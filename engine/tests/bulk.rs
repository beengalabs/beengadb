//! Bulk changes kept as rules: the same as changing each row, in
//! every answer, count, kept total, top list and index, before and after a
//! checkpoint and a restart.

use beenga_engine::db::{Db, Error, Output, Paging};
use beenga_engine::log::{Disk, Flush};
use beenga_engine::Value;
use std::path::{Path, PathBuf};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
    fn pick<'a>(&mut self, l: &[&'a str]) -> &'a str {
        l[self.below(l.len() as u64) as usize]
    }
}

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("beenga-bulk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &Path) -> Db {
    let mut p = Paging::new(dir.join("db.pages"));
    p.every = 0;
    let log = dir.join("db.log");
    Db::open_paged(p, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
}

fn rows(d: &mut Db, q: &str) -> Vec<Vec<Value>> {
    d.execute(q).unwrap_or_else(|e| panic!("{q}: {e}")).rows().to_vec()
}

fn done(d: &mut Db, s: &str) -> Result<(u64, u64), String> {
    match d.execute(s) {
        Ok(Output::Done { affected, matched, .. }) => Ok((affected, matched)),
        Ok(o) => panic!("{s}: {o:?}"),
        Err(e) => Err(e.to_string()),
    }
}

/// 4 leagues, 5 teams in each, 20 members in each team.
const SCHEMA: &str = "CREATE TABLE league (open INT NOT NULL);
    CREATE TABLE team IN league (active INT NOT NULL);
    CREATE TABLE member IN team (points INT, coins DECIMAL(12,2) NOT NULL, tag VARCHAR(10), INDEX points (points), INDEX by_coins (coins, points), INDEX tags (tag));
    CREATE TABLE badge IN member (n INT NOT NULL);
    CREATE TOP LIST tops ON team BY SUM(member.points);
    CREATE TOP LIST in_league ON team IN league BY SUM(member.coins);";

fn fill(d: &mut Db, r: &mut Rng) {
    d.execute_all(SCHEMA).unwrap();
    for l in 1..=4 {
        done(d, &format!("INSERT INTO league VALUES ({l}, 1)")).unwrap();
        for t in 1..=5 {
            done(d, &format!("INSERT INTO team (league_id, active) VALUES ({l}, {t})")).unwrap();
        }
    }
    for m in 1..=400u64 {
        let p = if r.one_in(8) { "NULL".into() } else { format!("{}", r.below(60) as i64 - 10) };
        done(d, &format!("INSERT INTO member (team_id, points, coins, tag) VALUES ({}, {p}, {}.{:02}, 't{}')", (m - 1) / 20 + 1, r.below(90), r.below(100), r.below(4))).unwrap();
        if m % 7 == 0 {
            done(d, &format!("INSERT INTO badge (member_id, n) VALUES ({m}, 1)")).unwrap();
        }
    }
}

const READS: [&str; 14] = [
    "SELECT * FROM member ORDER BY id",
    "SELECT * FROM team ORDER BY id",
    "SELECT COUNT(*), COUNT(points), SUM(points), SUM(coins) FROM member",
    "SELECT team_id, COUNT(points), SUM(points), SUM(coins) FROM member GROUP BY team_id ORDER BY team_id",
    "SELECT league_id, SUM(points), MIN(points), MAX(coins) FROM member GROUP BY league_id ORDER BY league_id",
    "SELECT SUM(points) FROM member WHERE team_id = 7",
    "SELECT team_id, SUM(points) FROM member GROUP BY team_id ORDER BY SUM(points) DESC, team_id LIMIT 5",
    "SELECT id FROM member WHERE points = 20 ORDER BY id",
    "SELECT id, points FROM member WHERE points BETWEEN 5 AND 35 ORDER BY id",
    "SELECT id FROM member WHERE coins >= 50 AND team_id = 3 ORDER BY id",
    "SELECT MIN(points), MAX(points) FROM member",
    "SELECT id, tag FROM member WHERE tag = 't2' ORDER BY id",
    "SELECT m.id, m.points, b.n FROM badge b JOIN member m ON m.id = b.member_id ORDER BY m.id",
    "SELECT id, points FROM member WHERE id = 33",
];

fn same(a: &mut Db, b: &mut Db, when: &str) {
    for q in READS {
        assert_eq!(rows(a, q), rows(b, q), "{when}: {q}");
    }
    for d in [a, b] {
        d.check_kept().unwrap_or_else(|e| panic!("{when}: {e}"));
        d.check_indexes().unwrap_or_else(|e| panic!("{when}: {e}"));
    }
}

fn bulk(r: &mut Rng) -> String {
    let set = match r.below(12) {
        0..=3 => format!("points = points + {}", r.below(40) as i64 - 15),
        4 => format!("points = points - {}", r.below(9)),
        5 => format!("points = {} * points", r.below(5) as i64 - 1),
        6 => format!("points = {}", r.pick(&["NULL", "0", "20", "-3"])),
        7 => format!("coins = coins + {}.{:02}", r.below(5), r.below(100)),
        8 => format!("coins = coins * 2, points = points + {}", r.below(4)),
        9 => format!("tag = 't{}'", r.below(4)),
        10 => format!("points = 5 + points, coins = coins - 1.5, tag = 't{}'", r.below(4)),
        _ => format!("coins = {}.25", r.below(80)),
    };
    let mut w = Vec::new();
    match r.below(6) {
        0 | 1 => w.push(format!("league_id = {}", 1 + r.below(5))),
        2 => w.push(format!("team_id = {}", 1 + r.below(21))),
        3 => w.push(format!("{} = league_id", 1 + r.below(4))),
        _ => {}
    }
    for _ in 0..[0, 0, 0, 1, 2][r.below(5) as usize] {
        let op = r.pick(&["=", "<>", "<", "<=", ">", ">="]);
        w.push(match r.below(3) {
            0 => format!("points {op} {}", r.below(50)),
            1 => format!("{} {op} points", r.below(50)),
            _ => format!("coins {op} {}.5", r.below(90)),
        });
    }
    format!("UPDATE member SET {set}{}", if w.is_empty() { String::new() } else { format!(" WHERE {}", w.join(" AND ")) })
}

fn small(r: &mut Rng) -> String {
    let id = 1 + r.below(420);
    match r.below(9) {
        0..=2 => format!("UPDATE member SET points = points + {} WHERE id = {id}", r.below(9)),
        3 => format!("INSERT INTO member (team_id, points, coins, tag) VALUES ({}, {}, 1.5, 't1')", 1 + r.below(20), r.below(50)),
        4 => format!("DELETE FROM member WHERE id = {id}"),
        5 => format!("UPDATE member SET team_id = {} WHERE id = {id}", 1 + r.below(20)),
        6 => format!("UPDATE team SET league_id = {} WHERE id = {}", 1 + r.below(4), 1 + r.below(20)),
        7 => format!("UPDATE member SET tag = 't3' WHERE points = {}", r.below(50)),
        _ => format!("INSERT INTO badge (member_id, n) VALUES ({id}, 2)"),
    }
}

/// Random work on two databases, one of which never makes a rule. After
/// each statement the counts are the same, and every few everything is.
fn both(seed: u64, steps: usize) -> usize {
    let mut r = Rng(seed * 7919 + 1);
    let (da, db) = (Dir::new(&format!("a{seed}")), Dir::new(&format!("b{seed}")));
    let (mut a, mut b) = (open(&da.0), open(&db.0));
    b.set_bulk(false);
    let mut same_fill = Rng(r.0);
    fill(&mut a, &mut r);
    fill(&mut b, &mut same_fill);
    let mut most = 0;
    for n in 0..steps {
        let s = match r.below(30) {
            0 => {
                a.checkpoint().unwrap();
                assert_eq!(a.bulk_rules(), 0, "a checkpoint writes every rule into the rows");
                continue;
            }
            1 => {
                drop(a);
                a = open(&da.0);
                continue;
            }
            2 => "ALTER TABLE member DROP INDEX tags, ADD INDEX tags (tag)".to_string(),
            3 => "CREATE INDEX extra ON member (points, tag)".into(),
            4 => "DROP INDEX extra ON member".into(),
            // Rolled back, with a bulk change in it, before and after changes to its rows.
            5 => {
                let (x, y, z) = (bulk(&mut r), small(&mut r), small(&mut r));
                for d in [&mut a, &mut b] {
                    let rules = d.bulk_rules();
                    d.execute("BEGIN").unwrap();
                    let _ = done(d, &y);
                    let _ = done(d, &x);
                    let _ = done(d, &z);
                    d.execute("ROLLBACK").unwrap();
                    assert!(d.bulk_rules() <= rules, "a rule left by a ROLLBACK");
                }
                continue;
            }
            6..=17 => bulk(&mut r),
            _ => small(&mut r),
        };
        let (x, y) = (done(&mut a, &s), done(&mut b, &s));
        assert_eq!(x.is_ok(), y.is_ok(), "seed {seed}, step {n}: {s}: {x:?} {y:?}");
        if x.is_ok() {
            assert_eq!(x, y, "seed {seed}, step {n}: {s}");
        }
        assert_eq!(b.bulk_rules(), 0);
        most = most.max(a.bulk_rules());
        if n % 5 == 0 {
            // One read, so that an index is asked for with the rest still stale.
            let q = READS[r.below(READS.len() as u64) as usize];
            assert_eq!(rows(&mut a, q), rows(&mut b, q), "seed {seed}, step {n}, after {s}: {q}");
            a.check_kept().unwrap_or_else(|e| panic!("seed {seed}, step {n}: {s}: {e}"));
            a.check_indexes().unwrap_or_else(|e| panic!("seed {seed}, step {n}: {s}: {e}"));
        }
        if n % 40 == 39 {
            same(&mut a, &mut b, &format!("seed {seed}, step {n}, after {s}"));
        }
    }
    same(&mut a, &mut b, "at the end");
    drop(a);
    let mut a = open(&da.0);
    same(&mut a, &mut b, "after a restart");
    most
}

#[test]
fn a_rule_is_the_same_as_changing_each_row() {
    let seeds: Vec<u64> = (1..=24).collect();
    let most: Vec<usize> = std::thread::scope(|s| seeds.chunks(6).map(|c| s.spawn(move || c.iter().map(|x| both(*x, 300)).max().unwrap())).collect::<Vec<_>>().into_iter().map(|t| t.join().unwrap()).collect());
    assert!(most.iter().all(|m| *m >= 5), "rules must pile up for this to say anything: {most:?}");
}

fn big(d: &mut Db, n: u64) {
    d.execute_all("CREATE TABLE g (x INT NOT NULL); CREATE TABLE m IN g (n INT NOT NULL, s SMALLINT, at DATETIME DEFAULT NULL, INDEX by_n (n));").unwrap();
    d.execute("INSERT INTO g VALUES (1, 0), (2, 0)").unwrap();
    for g in 1..=2 {
        let v: Vec<String> = (0..n).map(|i| format!("({g}, {i}, {})", i % 100)).collect();
        d.execute(&format!("INSERT INTO m (g_id, n, s) VALUES {}", v.join(", "))).unwrap();
    }
}

/// Which statements become a rule, and which must go row by row.
#[test]
fn what_becomes_a_rule() {
    let mut d = Db::in_memory();
    big(&mut d, 100);
    let mut rules = |s: &str| {
        let before = d.bulk_rules();
        d.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        d.bulk_rules() - before
    };
    for s in [
        "UPDATE m SET n = n + 1",
        "UPDATE m SET n = n + 1 WHERE g_id = 1",
        "UPDATE m SET m.n = 2 * m.n WHERE m.g_id = 2",
        "UPDATE m x SET x.s = 3 WHERE x.g_id = 2 AND x.n > 5",
        "UPDATE m SET s = NULL WHERE g_id = 1",
        "UPDATE m SET n = n - 1.0, s = 4",
    ] {
        assert_eq!(rules(s), 1, "{s}");
    }
    for s in [
        "UPDATE m SET n = n + 0",
        "UPDATE m SET n = n + 1 WHERE id = 5",
        "UPDATE m SET n = n + 1 WHERE id > 5",
        "UPDATE m SET n = n + 1 WHERE n > 5", // the index may be quicker
        "UPDATE m SET n = n + 1 WHERE g_id = 1 OR g_id = 2",
        "UPDATE m SET n = n + s WHERE s IS NOT NULL",
        "UPDATE m SET n = s WHERE s IS NOT NULL",
        "UPDATE m SET n = n / 1",
        "UPDATE m JOIN g ON g.id = m.g_id SET m.n = m.n + 1",
        "UPDATE m SET n = n + 1 WHERE g_id = 9",
        "UPDATE m SET n = n + 1 WHERE g_id = 1 AND s = 77",
        "UPDATE g SET x = x + 1",
    ] {
        assert_eq!(rules(s), 0, "{s}");
    }
    d.set_bulk(false);
    let before = d.bulk_rules();
    d.execute("UPDATE m SET n = n + 1").unwrap();
    assert_eq!(d.bulk_rules(), before);
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
}

/// Tables whose rows need more than the change itself go row by row.
#[test]
fn a_table_that_needs_each_row_looked_at_makes_no_rule() {
    let vals: Vec<String> = (1..=60).map(|i| format!("(1, {i})")).collect();
    for (ddl, ok) in [
        ("CREATE TABLE m IN g (n INT NOT NULL)", true),
        ("CREATE TABLE m IN g (n INT NOT NULL, twice INT AS (n * 2))", false),
        ("CREATE TABLE m IN g (n INT NOT NULL, CHECK (n < 1000))", false),
        ("CREATE TABLE m IN g (n INT NOT NULL, CHECK (SUM(n) >= 0))", false),
        ("CREATE TABLE m IN g (n INT NOT NULL, UNIQUE INDEX u (n))", false),
        ("CREATE TABLE m IN g (n INT NOT NULL, at DATETIME DEFAULT NULL ON UPDATE CURRENT_TIMESTAMP)", true),
    ] {
        let mut d = Db::in_memory();
        d.execute("CREATE TABLE g (x INT)").unwrap();
        d.execute("INSERT INTO g VALUES (1, 0)").unwrap();
        d.execute(ddl).unwrap_or_else(|e| panic!("{ddl}: {e}"));
        d.execute(&format!("INSERT INTO m (g_id, n) VALUES {}", vals.join(", "))).unwrap();
        assert_eq!(done(&mut d, "UPDATE m SET n = n + 100"), Ok((60, 60)), "{ddl}");
        assert_eq!(d.bulk_rules(), ok as usize, "{ddl}");
        d.check_kept().unwrap();
    }
    // A column that names rows, and one that rows elsewhere name.
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE a (code INT NOT NULL, UNIQUE INDEX c (code)); CREATE TABLE b (a_code INT, k INT, FOREIGN KEY (a_code) REFERENCES a (code))").unwrap();
    d.execute(&format!("INSERT INTO a VALUES {}", (1..=60).map(|i| format!("({i}, {i})")).collect::<Vec<_>>().join(", "))).unwrap();
    d.execute(&format!("INSERT INTO b (a_code, k) VALUES {}", (1..=60).map(|i| format!("({i}, 0)")).collect::<Vec<_>>().join(", "))).unwrap();
    assert!(d.execute("UPDATE b SET a_code = a_code + 1").is_err(), "61 names nothing");
    assert_eq!(done(&mut d, "UPDATE b SET a_code = 5"), Ok((59, 60)));
    assert_eq!(d.bulk_rules(), 0);
    assert_eq!(done(&mut d, "UPDATE b SET k = k + 1"), Ok((60, 60)));
    assert_eq!(d.bulk_rules(), 1);
}

/// One row that can't take the change: nothing changes, as row by row.
#[test]
fn a_value_past_its_column_changes_nothing() {
    for (first, second) in [("n + 1", "s + 32700"), ("n * 2", "s * 400"), ("n + 1", "s - 32769")] {
        let mut d = Db::in_memory();
        big(&mut d, 100);
        d.execute(&format!("UPDATE m SET n = {first}")).unwrap();
        let before = rows(&mut d, "SELECT * FROM m ORDER BY id");
        let e = done(&mut d, &format!("UPDATE m SET n = n + 5, s = {second}")).unwrap_err();
        assert!(e.contains("out of range"), "{e}");
        assert_eq!(rows(&mut d, "SELECT * FROM m ORDER BY id"), before, "{second}");
        assert_eq!(d.bulk_rules(), 1);
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
    // The bounds follow the rules: 99 + 32000 fits, and twice doesn't.
    let mut d = Db::in_memory();
    big(&mut d, 100);
    done(&mut d, "UPDATE m SET s = s + 32000").unwrap();
    assert!(done(&mut d, "UPDATE m SET s = s + 32000").is_err());
    // One group is near the edge and the other isn't.
    done(&mut d, "UPDATE m SET s = 1 WHERE g_id = 2").unwrap();
    assert_eq!(done(&mut d, "UPDATE m SET s = s + 32000 WHERE g_id = 2"), Ok((100, 100)));
    // And the same when the rows were there before the program started.
    let dir = Dir::new("bounds");
    let mut d = open(&dir.0);
    big(&mut d, 100);
    d.checkpoint().unwrap();
    drop(d);
    let mut d = open(&dir.0);
    assert!(done(&mut d, "UPDATE m SET s = s + 32700").is_err());
    assert_eq!(done(&mut d, "UPDATE m SET s = s + 32600"), Ok((200, 200)));
    assert_eq!(d.bulk_rules(), 1);
}

#[test]
fn on_update_times_are_given_to_rows_that_change() {
    let mut d = Db::in_memory();
    d.execute_all("CREATE TABLE m (n INT, at DATETIME DEFAULT NULL ON UPDATE CURRENT_TIMESTAMP)").unwrap();
    d.execute(&format!("INSERT INTO m (n) VALUES {}", (1..=80).map(|i| if i <= 40 { format!("({i})") } else { "(NULL)".into() }).collect::<Vec<_>>().join(", "))).unwrap();
    assert_eq!(done(&mut d, "UPDATE m SET n = n + 1"), Ok((40, 80)));
    assert_eq!(d.bulk_rules(), 1);
    assert_eq!(rows(&mut d, "SELECT COUNT(*), COUNT(at), MIN(id), MAX(id) FROM m WHERE at IS NOT NULL"), vec![vec![Value::Int(40), Value::Int(40), Value::Int(1), Value::Int(40)]]);
    d.check_kept().unwrap();
}

fn run(d: &mut Db, c: u64, s: &str) -> Result<Output, Error> {
    let r = d.run_as(c, beenga_engine::sql::parse(s).unwrap().remove(0), false);
    d.stop_waiting(c);
    r
}

/// Every table's rows.
fn all_of(d: &mut Db) -> Vec<(Value, Vec<Vec<Value>>)> {
    rows(d, "SHOW TABLES").into_iter().map(|t| (t[0].clone(), rows(d, &format!("SELECT * FROM {} ORDER BY id", t[0])))).collect()
}

fn waits(d: &mut Db, c: u64, s: &str) -> bool {
    match run(d, c, s) {
        Err(Error::Blocked(on)) => {
            assert!(!on.contains(&c) && !on.is_empty());
            true
        }
        Ok(_) => false,
        Err(e) => panic!("{s}: {e}"),
    }
}

/// A bulk change is a rule while other transactions are open. It waits for
/// one that changed or locked a row it is over, and for no other.
#[test]
fn a_rule_while_others_have_transactions_open() {
    let mut d = Db::in_memory();
    big(&mut d, 100);
    run(&mut d, 1, "BEGIN").unwrap();
    run(&mut d, 1, "UPDATE m SET n = 1000 WHERE id = 3").unwrap();
    for s in ["UPDATE m SET n = n + 1 WHERE g_id = 1", "UPDATE m SET n = n + 1", "UPDATE m SET n = n + 1 WHERE g_id = 1 AND n > 5"] {
        assert!(waits(&mut d, 2, s), "{s}");
    }
    assert_eq!(d.bulk_rules(), 0);
    run(&mut d, 2, "UPDATE m SET n = n + 1 WHERE g_id = 2").unwrap();
    assert_eq!(d.bulk_rules(), 1);
    // The rule is committed: the other's ROLLBACK leaves it, and puts its own row back.
    run(&mut d, 1, "ROLLBACK").unwrap();
    assert_eq!(rows(&mut d, "SELECT n FROM m WHERE id IN (3, 103) ORDER BY id"), vec![vec![Value::Int(2)], vec![Value::Int(3)]]);
    for lock in ["SELECT * FROM m WHERE id = 103", "SELECT * FROM m WHERE g_id = 2", "SELECT * FROM m WHERE s = 'none'"] {
        run(&mut d, 1, "BEGIN").unwrap();
        d.run_as(1, beenga_engine::sql::parse(lock).unwrap().remove(0), true).unwrap();
        assert!(waits(&mut d, 2, "UPDATE m SET n = n + 1 WHERE g_id = 2"), "{lock}");
        run(&mut d, 1, "ROLLBACK").unwrap();
    }
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
}

/// Once its transaction has ended, a rule is like any other: no one waits for
/// it, and the next change to the table's definition works it into the rows.
#[test]
fn a_rule_whose_transaction_ended_holds_no_one_up() {
    for end in ["COMMIT", "ROLLBACK"] {
        let mut d = Db::in_memory();
        big(&mut d, 100);
        let before = rows(&mut d, "SELECT n FROM m ORDER BY id");
        run(&mut d, 1, "BEGIN").unwrap();
        run(&mut d, 1, "UPDATE m SET n = n + 1").unwrap();
        assert!(waits(&mut d, 2, "CREATE INDEX by_both ON m (s, n)"), "the rule isn't committed");
        run(&mut d, 1, end).unwrap();
        run(&mut d, 2, "CREATE INDEX by_both ON m (s, n)").unwrap_or_else(|e| panic!("after {end}: {e}"));
        let after = rows(&mut d, "SELECT n FROM m ORDER BY id");
        assert_eq!(after == before, end == "ROLLBACK");
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
}

/// A rule made inside a transaction: others wait for the rows it changed and
/// for no others, see totals without it, and a ROLLBACK leaves nothing of it.
#[test]
fn a_rule_inside_a_transaction() {
    for end in ["ROLLBACK", "COMMIT"] {
        let mut d = Db::in_memory();
        big(&mut d, 100);
        let before = rows(&mut d, "SELECT * FROM m ORDER BY id");
        run(&mut d, 1, "BEGIN").unwrap();
        run(&mut d, 1, "UPDATE m SET n = n + 1000 WHERE g_id = 1 AND n >= 50").unwrap();
        assert_eq!(d.bulk_rules(), 1);
        for (s, wait) in [
            ("SELECT n FROM m WHERE id = 60", true),
            ("SELECT n FROM m WHERE id = 10", false), // under the place, not changed
            ("SELECT n FROM m WHERE id = 110", false),
            ("SELECT id, n FROM m WHERE g_id = 1", true),
            ("SELECT id, n FROM m WHERE g_id = 2", false),
            ("SELECT id FROM m WHERE n = 1060", true),
            ("SELECT id FROM m WHERE n = 60", true), // it was one of them, and is again after a ROLLBACK
            ("SELECT id FROM m WHERE n = 20", false),
            ("SELECT MAX(n) FROM m", true),
            ("SELECT SUM(n) FROM m", false),
            ("UPDATE m SET n = 1 WHERE id = 60", true),
            ("DELETE FROM m WHERE id = 60", true),
            ("INSERT INTO m (g_id, n) VALUES (1, 5000)", true),
            ("UPDATE m SET g_id = 1 WHERE id = 110", true),
            ("DELETE FROM g WHERE id = 1", true),
            ("UPDATE m SET n = n + 1 WHERE g_id = 1", true),
            ("UPDATE m SET n = n + 1", true),
            ("DROP TABLE m", true),
            ("ALTER TABLE m ADD COLUMN z INT", true),
            ("CREATE INDEX another ON m (n)", true),
        ] {
            assert_eq!(waits(&mut d, 2, s), wait, "{s}");
        }
        assert_eq!(run(&mut d, 2, "SELECT SUM(n), COUNT(n) FROM m WHERE g_id = 1").unwrap().rows(), [vec![Value::Dec { v: 4950, s: 0 }, Value::Int(100)]]);
        assert_eq!(run(&mut d, 1, "SELECT SUM(n), COUNT(n) FROM m WHERE g_id = 1").unwrap().rows(), [vec![Value::Dec { v: 54950, s: 0 }, Value::Int(100)]]);
        assert_eq!(run(&mut d, 1, "SELECT id FROM m WHERE n = 1060").unwrap().rows(), [vec![Value::Int(61)]]);
        run(&mut d, 1, end).unwrap();
        let after = rows(&mut d, "SELECT * FROM m ORDER BY id");
        assert_eq!(after == before, end == "ROLLBACK");
        assert!(!waits(&mut d, 2, "SELECT n FROM m WHERE id = 60"));
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
}

/// A transaction can make more rules over one place than are kept there:
/// past that it goes row by row, and a ROLLBACK still leaves nothing.
#[test]
fn many_rules_in_one_transaction() {
    for end in ["ROLLBACK", "COMMIT"] {
        let mut d = Db::in_memory();
        big(&mut d, 60);
        let was = rows(&mut d, "SELECT * FROM m ORDER BY id");
        run(&mut d, 1, "BEGIN").unwrap();
        for _ in 0..80 {
            run(&mut d, 1, "UPDATE m SET n = n + 1 WHERE g_id = 1").unwrap();
        }
        assert_eq!(d.bulk_rules(), 64);
        run(&mut d, 1, end).unwrap();
        let by = if end == "COMMIT" { 80 } else { 0 };
        let want: Vec<Value> = was.iter().map(|r| match (&r[1], &r[2]) {
            (Value::Int(1), Value::Int(n)) => Value::Int(n + by),
            (_, n) => n.clone(),
        }).collect();
        assert_eq!(rows(&mut d, "SELECT * FROM m ORDER BY id").iter().map(|r| r[2].clone()).collect::<Vec<_>>(), want, "{end}");
        d.check_kept().unwrap();
        d.check_indexes().unwrap();
    }
}

/// The same for a row another connection's bulk change learned the limits around.
#[test]
fn limits_learned_beside_a_transaction_are_widened_by_its_rollback() {
    let dir = Dir::new("beside");
    let mut d = open(&dir.0);
    big(&mut d, 100);
    done(&mut d, "UPDATE m SET n = 2147483647 WHERE id = 5").unwrap();
    drop(d);
    let mut d = open(&dir.0); // no values known
    run(&mut d, 1, "BEGIN").unwrap();
    run(&mut d, 1, "UPDATE m SET n = 0 WHERE id = 5").unwrap();
    run(&mut d, 2, "UPDATE m SET n = n + 1 WHERE g_id = 2").unwrap();
    assert_eq!(d.bulk_rules(), 1);
    run(&mut d, 1, "ROLLBACK").unwrap();
    let was = rows(&mut d, "SELECT * FROM m ORDER BY id");
    done(&mut d, "UPDATE m SET n = n + 1 WHERE g_id = 1").unwrap_err();
    assert_eq!(rows(&mut d, "SELECT * FROM m ORDER BY id"), was);
}

/// Rules of a transaction's own with everything else it can do to their
/// table: rows changed between them, an index made, read and dropped, the
/// table itself dropped, emptied and renamed.
#[test]
fn a_transaction_with_rules_and_the_rest_rolls_back_whole() {
    let mid = "UPDATE m SET n = n + 5 WHERE g_id = 1; UPDATE m SET n = 7 WHERE id = 3; UPDATE m SET n = n * 2 WHERE g_id = 1; UPDATE m SET g_id = 2 WHERE id = 4; DELETE FROM m WHERE id = 5; INSERT INTO m (g_id, n) VALUES (1, 70); SELECT id FROM m WHERE n = 30; UPDATE m SET n = n - 1; UPDATE m SET n = 8 WHERE id = 3";
    for last in ["DROP TABLE m", "TRUNCATE TABLE m", "RENAME TABLE m TO mm", "DROP INDEX by_n ON m", "CREATE INDEX two ON m (n, s)", "DELETE FROM g WHERE id = 1", "SELECT MAX(n) FROM m"] {
        for after in ["ROLLBACK", "COMMIT"] {
            let dir = Dir::new(&format!("rest{}{after}", last.len()));
            let (mut d, mut e) = (open(&dir.0), Db::in_memory());
            e.set_bulk(false);
            for x in [&mut d, &mut e] {
                big(x, 100);
                done(x, "UPDATE m SET n = n + 1 WHERE g_id = 2").unwrap(); // committed before it
            }
            let was = rows(&mut d, "SELECT * FROM m ORDER BY id");
            for x in [&mut d, &mut e] {
                x.execute("BEGIN").unwrap();
                for s in mid.split("; ") {
                    x.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"));
                }
            }
            assert_eq!((d.bulk_rules(), e.bulk_rules()), (4, 0));
            for x in [&mut d, &mut e] {
                x.execute(last).unwrap_or_else(|e| panic!("{last}: {e}"));
                x.execute(after).unwrap();
                x.check_kept().unwrap_or_else(|x| panic!("{last}, {after}: {x}"));
                x.check_indexes().unwrap_or_else(|x| panic!("{last}, {after}: {x}"));
            }
            if after == "ROLLBACK" {
                assert_eq!(rows(&mut d, "SELECT * FROM m ORDER BY id"), was, "{last}");
                assert_eq!(d.bulk_rules(), 1, "{last}");
                done(&mut d, "UPDATE m SET n = n + 1").unwrap();
                done(&mut e, "UPDATE m SET n = n + 1").unwrap();
            }
            let (x, y) = (all_of(&mut d), all_of(&mut e));
            assert_eq!(x, y, "{last}, {after}");
            drop(d);
            assert_eq!(all_of(&mut open(&dir.0)), y, "{last}, {after}, replayed");
        }
    }
}

/// Values learned while a transaction had them changed don't outlive its
/// ROLLBACK: a later rule is still refused when a value has no room for it.
#[test]
fn limits_learned_during_a_transaction_are_not_kept_after_its_rollback() {
    for change in ["UPDATE m SET n = 0", "UPDATE m SET n = 0 WHERE id = 5"] {
        let dir = Dir::new(&format!("limits{}", change.len()));
        let mut d = open(&dir.0);
        big(&mut d, 100);
        done(&mut d, "UPDATE m SET n = 2147483647 WHERE id = 5").unwrap();
        drop(d);
        let mut d = open(&dir.0); // no values known
        run(&mut d, 1, "BEGIN").unwrap();
        run(&mut d, 1, change).unwrap();
        run(&mut d, 1, "UPDATE m SET n = n + 1 WHERE g_id = 1").unwrap();
        run(&mut d, 1, "ROLLBACK").unwrap();
        let was = rows(&mut d, "SELECT * FROM m ORDER BY id");
        done(&mut d, "UPDATE m SET n = n + 1 WHERE g_id = 1").unwrap_err();
        assert_eq!(rows(&mut d, "SELECT * FROM m ORDER BY id"), was);
    }
}

/// Five connections with transactions of bulk changes, single rows, moves,
/// deletes, dropped indexes and tables, against a database that changes each
/// row: whatever doesn't wait gives the same, and so does the log replayed.
#[test]
fn rules_and_transactions_side_by_side() {
    let one = |seed: u64| {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let dir = Dir::new(&format!("side{seed}"));
        let (mut d, mut e) = (open(&dir.0), Db::in_memory());
        let same_rows = r.below(u64::MAX);
        for x in [&mut d, &mut e] {
            fill(x, &mut Rng(same_rows | 1));
        }
        e.set_bulk(false);
        let (mut ruled, mut waited, mut undone, mut ended) = (0, 0, 0, 0);
        let mut inside = [false; 6];
        for step in 0..260 {
            let c = 1 + r.below(5);
            let m = 1 + r.below(400);
            let s = match r.below(24) {
                0..=2 if !inside[c as usize] => "BEGIN".to_string(),
                0 => "ROLLBACK".into(),
                1 | 2 => "COMMIT".into(),
                3..=10 => bulk(&mut r),
                11 | 12 => format!("UPDATE member SET points = points + 3 WHERE id = {m}"),
                13 => format!("UPDATE member SET team_id = {} WHERE id = {m}", 1 + r.below(20)),
                14 => format!("DELETE FROM member WHERE id = {m}"),
                15 => format!("INSERT INTO member (team_id, points, coins, tag) VALUES ({}, {}, 1.5, 't1')", 1 + r.below(20), r.below(50)),
                16 => format!("UPDATE team SET league_id = {} WHERE id = {}", 1 + r.below(4), 1 + r.below(20)),
                17 if r.one_in(4) => "DROP INDEX points ON member".into(),
                18 if r.one_in(4) => "CREATE INDEX points ON member (points)".into(),
                19 if r.one_in(6) && inside[c as usize] => "DROP TABLE badge".into(),
                20 if r.one_in(3) && inside[c as usize] => "DROP TABLE member".into(),
                _ => r.pick(&READS).to_string(),
            };
            let before = d.bulk_rules();
            let a = run(&mut d, c, &s);
            let when = format!("seed {seed}, step {step}, connection {c}: {s}");
            match &a {
                Err(Error::Blocked(_)) => {
                    // Rules hold a place whole, so they may wait where single rows needn't.
                    waited += 1;
                    d.check_kept().unwrap_or_else(|x| panic!("{when}: {x}"));
                    d.check_indexes().unwrap_or_else(|x| panic!("{when}: {x}"));
                    continue;
                }
                Err(Error::Deadlock) => panic!("{when}: no one is left waiting"),
                _ => {}
            }
            let b = run(&mut e, c, &s);
            match (&a, &b) {
                (Ok(x), Ok(y)) => assert_eq!(x, y, "{when}"),
                (Err(_), Err(y)) if !matches!(y, Error::Blocked(_)) => {}
                _ => panic!("{when}: {a:?} with rules, {b:?} without"),
            }
            if a.is_ok() {
                ruled += (d.bulk_rules() > before) as u32;
                match s.as_str() {
                    "BEGIN" => inside[c as usize] = true,
                    "COMMIT" | "ROLLBACK" => {
                        inside[c as usize] = false;
                        ended += 1;
                        undone += (s == "ROLLBACK") as u32;
                    }
                    _ => {}
                }
            }
            d.check_kept().unwrap_or_else(|x| panic!("{when}: {x}"));
            d.check_indexes().unwrap_or_else(|x| panic!("{when}: {x}"));
            if s.starts_with("DROP TABLE") && a.is_ok() {
                // It comes back whole, its rules with it.
                for x in [&mut d, &mut e] {
                    run(x, c, "ROLLBACK").unwrap();
                }
                inside[c as usize] = false;
                undone += 1;
            }
            if inside.iter().all(|x| !x) {
                same(&mut d, &mut e, &when);
                if r.one_in(3) {
                    d.checkpoint().unwrap();
                }
                if r.one_in(3) {
                    drop(d);
                    d = open(&dir.0);
                    same(&mut d, &mut e, &format!("{when}, opened again"));
                }
            }
        }
        for c in 1..=5 {
            for x in [&mut d, &mut e] {
                run(x, c, if seed % 2 == 0 { "ROLLBACK" } else { "COMMIT" }).unwrap();
            }
        }
        same(&mut d, &mut e, &format!("seed {seed}, at the end"));
        drop(d);
        same(&mut open(&dir.0), &mut e, &format!("seed {seed}, replayed"));
        (ruled, waited, undone, ended)
    };
    let all: Vec<_> = std::thread::scope(|s| {
        let ts: Vec<_> = (0..4u64).map(|t| s.spawn(move || (0..10).map(|i| one(1 + t * 10 + i)).collect::<Vec<_>>())).collect();
        ts.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    let sum = all.iter().fold((0, 0, 0, 0), |a, b| (a.0 + b.0, a.1 + b.1, a.2 + b.2, a.3 + b.3));
    println!("rules, waits, rollbacks, transactions: {sum:?}");
    assert!(sum.0 > 500 && sum.1 > 500 && sum.2 > 100 && sum.3 > 300, "{sum:?}");
}

/// Rules over one place are written into its rows before they grow too many.
#[test]
fn rules_do_not_pile_up_for_ever() {
    let dir = Dir::new("pile");
    let mut d = open(&dir.0);
    big(&mut d, 60);
    d.checkpoint().unwrap();
    for i in 0..300 {
        done(&mut d, &format!("UPDATE m SET n = n + 1 WHERE g_id = {}", 1 + i % 2)).unwrap();
        if i % 50 == 7 {
            done(&mut d, "UPDATE m SET n = n * 1000").unwrap_or((0, 0));
            done(&mut d, "UPDATE m SET n = 1").unwrap();
        }
        assert!(d.bulk_rules() <= 64 * 3);
    }
    let want = rows(&mut d, "SELECT * FROM m ORDER BY id");
    assert_eq!(want[0][2], Value::Int(1 + 21), "42 rounds after the last reset, half of them in each group");
    d.check_kept().unwrap();
    d.check_indexes().unwrap();
    drop(d);
    assert_eq!(rows(&mut open(&dir.0), "SELECT * FROM m ORDER BY id"), want);
}

/// A reader sharing the database is sent back when it needs an index that a
/// rule hasn't reached; one that needs none isn't.
#[test]
fn a_shared_read_never_uses_a_stale_index() {
    let mut d = Db::in_memory();
    big(&mut d, 100);
    let read = |d: &Db, s: &str| d.read_as(5, &beenga_engine::sql::parse(s).unwrap()[0]).map(|r| r.unwrap().rows().to_vec());
    let (by_index, by_owner) = ("SELECT id FROM m WHERE n = 7 ORDER BY id", "SELECT SUM(n) FROM m WHERE g_id = 1");
    assert_eq!(read(&d, by_index).unwrap(), vec![vec![Value::Int(8)], vec![Value::Int(108)]]);
    d.execute("UPDATE m SET n = n + 1 WHERE g_id = 1").unwrap();
    assert_eq!(read(&d, by_index), None);
    assert_eq!(read(&d, "SELECT MAX(n) FROM m"), None);
    assert_eq!(read(&d, by_owner).unwrap(), vec![vec![Value::Dec { v: 5050, s: 0 }]]);
    // With the database to itself it runs, and from then on readers can share again.
    let q = beenga_engine::sql::parse(by_index).unwrap().remove(0);
    assert_eq!(d.run_as(5, q, false).unwrap().rows().to_vec(), vec![vec![Value::Int(7)], vec![Value::Int(108)]]);
    assert_eq!(read(&d, by_index).unwrap(), vec![vec![Value::Int(7)], vec![Value::Int(108)]]);
    assert_eq!(d.bulk_rules(), 1, "the rows still have the rule to come");
}

/// A checkpoint writes only the blocks a rule is over, and what it wrote is
/// in memory for the next read, never past the cache's limit.
#[test]
fn a_checkpoint_writes_what_a_rule_is_over_and_keeps_it_at_hand() {
    for cache in [64 << 20, 1 << 20] {
        let dir = Dir::new(&format!("warm{cache}"));
        let log = dir.0.join("db.log");
        let mut p = Paging::new(dir.0.join("db.pages"));
        (p.every, p.cache) = (0, cache);
        let mut d = Db::open_paged(p, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
        d.execute("CREATE TABLE g (x INT NOT NULL)").unwrap();
        d.execute("CREATE TABLE m IN g (n INT NOT NULL)").unwrap();
        for g in 1..=20 {
            done(&mut d, &format!("INSERT INTO g VALUES ({g}, 0)")).unwrap();
            done(&mut d, &format!("INSERT INTO m (g_id, n) VALUES {}", (0..1000).map(|i| format!("({g}, {i})")).collect::<Vec<_>>().join(", "))).unwrap();
        }
        let first = d.checkpoint().unwrap();
        done(&mut d, "UPDATE m SET n = n + 1 WHERE g_id = 7").unwrap();
        let next = d.checkpoint().unwrap();
        assert_eq!(d.bulk_rules(), 0);
        assert!(next.written.blocks * 8 < first.written.blocks, "one group of twenty: {:?} after {:?}", next.written, first.written);
        let before = d.cache_use().unwrap();
        assert_eq!(rows(&mut d, "SELECT SUM(n + 0) FROM m WHERE g_id = 7"), vec![vec![Value::Dec { v: 500500, s: 0 }]]);
        assert_eq!(rows(&mut d, "SELECT SUM(n + 0) FROM m WHERE g_id = 8"), vec![vec![Value::Dec { v: 499500, s: 0 }]]);
        let after = d.cache_use().unwrap();
        assert!(after.bytes <= cache, "{after:?}");
        assert_eq!(after.misses == before.misses, cache > 1 << 20, "{before:?} {after:?}");
        d.check_kept().unwrap();
        drop(d);
        let mut d = open(&dir.0);
        assert_eq!(d.replayed(), 0);
        assert_eq!(rows(&mut d, "SELECT MIN(n), MAX(n) FROM m WHERE g_id = 7"), vec![vec![Value::Int(1), Value::Int(1000)]]);
        assert_eq!(rows(&mut d, "SELECT SUM(n), SUM(n + 0) FROM m"), vec![vec![Value::Dec { v: 9991000, s: 0 }; 2]]);
    }
}

/// An index dropped before it caught up with a rule, and brought back
/// when the ALTER that also wrote the rule into the rows fails, is right.
#[test]
fn an_index_dropped_while_stale_comes_back_right() {
    let mut d = Db::in_memory();
    big(&mut d, 100);
    d.execute("UPDATE m SET n = n + 1000 WHERE g_id = 1").unwrap();
    assert_eq!(d.bulk_rules(), 1);
    // Drops the index, writes the rows anew, and then fails: `s` repeats.
    let e = d.execute("ALTER TABLE m DROP INDEX by_n, ADD COLUMN more INT, ADD UNIQUE INDEX u (s)").unwrap_err().to_string();
    assert!(e.contains("can't be unique") || e.contains("Duplicate"), "{e}");
    d.check_indexes().unwrap();
    d.check_kept().unwrap();
    assert_eq!(rows(&mut d, "SELECT id FROM m WHERE n = 1007"), vec![vec![Value::Int(8)]]);
    assert_eq!(rows(&mut d, "SELECT id FROM m WHERE n = 7"), vec![vec![Value::Int(108)]]);
}

/// Everything a rule says is in the log: a restart gives the same rows, the
/// times given by ON UPDATE included, with the rule still to be written in.
#[test]
fn a_rule_read_back_from_the_log_is_whole() {
    let dir = Dir::new("log");
    let mut d = open(&dir.0);
    d.execute("CREATE TABLE g (x INT)").unwrap();
    d.execute("INSERT INTO g VALUES (1, 0), (2, 0)").unwrap();
    d.execute("CREATE TABLE m IN g (n INT, c DECIMAL(9,2), s VARCHAR(9), at DATETIME DEFAULT NULL ON UPDATE CURRENT_TIMESTAMP)").unwrap();
    d.execute(&format!("INSERT INTO m (g_id, n, c, s) VALUES {}", (0..200).map(|i| format!("({}, {i}, {i}.5, 'a')", 1 + i % 2)).collect::<Vec<_>>().join(", "))).unwrap();
    for (n, s) in [
        "UPDATE m SET n = n - 3, s = 'b' WHERE g_id = 1 AND c >= 20.5",
        "UPDATE m SET c = c * -2",
        "UPDATE m SET n = NULL WHERE n < 90 AND c <> 3 AND g_id = 2",
        "UPDATE m SET n = 1 + n WHERE n > 60 AND n <= 190",
    ].iter().enumerate() {
        done(&mut d, s).unwrap();
        assert_eq!(d.bulk_rules(), n + 1, "{s}");
        let want = rows(&mut d, "SELECT * FROM m ORDER BY id");
        assert!(want.iter().any(|r| !r[r.len() - 1].is_null()), "times were given");
        drop(d);
        d = open(&dir.0);
        assert_eq!(d.bulk_rules(), n + 1);
        assert_eq!(rows(&mut d, "SELECT * FROM m ORDER BY id"), want, "{s}");
        d.check_kept().unwrap();
    }
}
