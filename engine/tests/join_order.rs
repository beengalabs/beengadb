//! Inner joins start from the table WHERE finds through an index, whatever
//! order they are written in. The rows are the same as in the order written.

use beenga_engine::log::Mem;
use beenga_engine::*;

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn plan(d: &mut Db, q: &str) -> String {
    ok(d, &format!("EXPLAIN {q}")).rows().iter().map(|r| r[0].to_string()).collect::<Vec<_>>().join("\n")
}

/// The first table read: the first `read` line of the plan.
fn first_read(d: &mut Db, q: &str) -> String {
    let p = plan(d, q);
    let line = p.lines().find(|l| l.trim_start().starts_with("read ")).unwrap_or_else(|| panic!("{p}"));
    line.trim_start().split_whitespace().nth(1).unwrap().to_string()
}

/// A query's rows, sorted, as lines.
fn sorted(d: &mut Db, q: &str) -> Vec<String> {
    let mut v: Vec<String> = ok(d, q).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect();
    v.sort();
    v
}

/// The same columns taken from `SELECT *`, which is never reordered.
fn by_star(d: &mut Db, cols: &[&str], rest: &str) -> Vec<String> {
    let Output::Rows { columns, rows } = ok(d, &format!("SELECT * {rest}")) else { panic!() };
    let at: Vec<usize> = cols.iter().map(|c| columns.iter().position(|k| k.name == *c).unwrap_or_else(|| panic!("no column {c}"))).collect();
    let mut v: Vec<String> = rows.iter().map(|r| at.iter().map(|i| r[*i].to_string()).collect::<Vec<_>>().join("|")).collect();
    v.sort();
    v
}

fn tables(d: &mut Db, n: u64) {
    ok(
        d,
        "CREATE TABLE task (tid INT AUTO_INCREMENT PRIMARY KEY, tuid VARCHAR(8), likes INT, KEY t_uid (tuid));
         CREATE TABLE pts (pid INT AUTO_INCREMENT PRIMARY KEY, puid VARCHAR(8), score INT, UNIQUE KEY p_uid (puid));
         CREATE TABLE sums (sid INT AUTO_INCREMENT PRIMARY KEY, suid VARCHAR(8), code VARCHAR(8), act INT, UNIQUE KEY s_uid (suid), KEY s_code (code));
         CREATE TABLE plain (xid INT AUTO_INCREMENT PRIMARY KEY, xuid VARCHAR(8), note VARCHAR(8))",
    );
    // Deterministic, with repeats and NULLs in the joined columns and gaps between the tables.
    let mut x = 88172645463325252u64;
    let mut next = |m: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % m
    };
    for i in 0..n {
        let u = |k: u64| if k % 11 == 0 { "NULL".to_string() } else { format!("'u{}'", k % (n / 2).max(1)) };
        ok(d, &format!("INSERT INTO task (tuid, likes) VALUES ({}, {})", u(next(1000)), next(5)));
        ok(d, &format!("INSERT IGNORE INTO pts (puid, score) VALUES ('u{}', {})", next(n), next(50)));
        ok(d, &format!("INSERT IGNORE INTO sums (suid, code, act) VALUES ('u{}', 'c{}', {})", next(n), next(n / 3 + 1), i));
        ok(d, &format!("INSERT INTO plain (xuid, note) VALUES ({}, 'n{}')", u(next(1000)), next(4)));
    }
}

#[test]
fn the_join_starts_where_the_filter_finds_a_row() {
    let mut d = db();
    tables(&mut d, 60);
    // As a real app's procedure is written: the filter is on the last table.
    let q = "SELECT score, likes, act FROM task t JOIN pts p ON t.tuid = p.puid JOIN sums s ON s.suid = t.tuid WHERE s.code = 'c3'";
    assert_eq!(first_read(&mut d, q), "sums", "{}", plan(&mut d, q));
    let p = plan(&mut d, q);
    assert!(!p.contains("every row"), "no table is read whole:\n{p}");
    // Written starting from the filtered table, or with nothing an index finds, the order stays.
    for (q, first) in [
        ("SELECT act FROM sums s JOIN task t ON s.suid = t.tuid WHERE s.code = 'c3'", "sums"),
        ("SELECT act FROM task t JOIN sums s ON s.suid = t.tuid WHERE s.act = 3", "task"),
        ("SELECT act FROM task t JOIN sums s ON s.suid = t.tuid WHERE s.code > 'c3'", "task"),
        ("SELECT act FROM task t LEFT JOIN sums s ON s.suid = t.tuid WHERE s.code = 'c3'", "task"),
        ("SELECT * FROM task t JOIN sums s ON s.suid = t.tuid WHERE s.code = 'c3'", "task"),
        ("SELECT act FROM task t JOIN sums s ON s.suid = t.tuid WHERE t.tuid = 'u1' AND s.code = 'c3'", "task"),
        // A unique index beats one that isn't.
        ("SELECT act FROM task t JOIN sums s ON s.suid = t.tuid WHERE t.tuid = 'u1' AND s.suid = 'u1'", "sums"),
        ("SELECT act FROM task t JOIN sums s ON s.suid = t.tuid WHERE 7 = sid", "sums"),
    ] {
        assert_eq!(first_read(&mut d, q), first, "{q}\n{}", plan(&mut d, q));
    }
}

#[test]
fn the_rows_are_those_of_the_order_written() {
    let mut d = db();
    tables(&mut d, 60);
    let joins = [
        "FROM task t JOIN pts p ON t.tuid = p.puid JOIN sums s ON s.suid = t.tuid",
        "FROM task t JOIN pts p ON t.tuid = p.puid JOIN sums s ON s.suid = p.puid",
        "FROM task JOIN pts ON tuid = puid JOIN sums ON suid = tuid",
        "FROM task t JOIN sums s ON s.suid = t.tuid AND s.act > t.likes",
        "FROM plain x JOIN task t ON x.xuid = t.tuid JOIN sums s ON s.suid = t.tuid AND x.note <> 'n1'",
        "FROM plain x JOIN task t ON x.xuid = t.tuid JOIN pts p ON 1 = 1 JOIN sums s ON s.suid = p.puid",
        "FROM task t, sums s JOIN pts p ON p.puid = s.suid",
        "FROM task t CROSS JOIN sums s JOIN pts p ON p.puid = s.suid AND p.puid = t.tuid",
    ];
    let filters = [
        "s.code = 'c3'", "code = 'c5'", "'c1' = s.code AND likes < 3", "s.suid = 'u7'", "sid = 12", "s.code = 'none'", "s.code = 'c2' OR s.code = 'c4'",
        "s.code = 'c3' AND t.tuid IS NOT NULL", "s.code IN ('c3')", "s.code = 'c6' AND tid IN (SELECT tid FROM task WHERE likes > 1)", "puid = 'u9'", "suid = 'u9' AND code = 'c0'",
    ];
    let (mut moved, mut ran, mut with_rows) = (0, 0, 0);
    for j in joins {
        for f in filters {
            // A filter that names an alias this join doesn't have isn't a query.
            if (f.contains("s.") && !j.contains(" s ") && !j.ends_with(" s")) || (f.contains("t.") && !j.contains(" t ") && !j.contains(" t,")) || ((f.contains("puid") || f.contains("pts")) && !j.contains("pts")) {
                continue;
            }
            let cols: Vec<&str> = ["tid", "likes", "sid", "act", "code"].into_iter().collect();
            let rest = format!("{j} WHERE {f}");
            let q = format!("SELECT {} {rest}", cols.join(", "));
            let want = by_star(&mut d, &cols, &rest);
            assert_eq!(sorted(&mut d, &q), want, "{q}\n{}", plan(&mut d, &q));
            // Counted, the same.
            assert_eq!(sorted(&mut d, &format!("SELECT COUNT(*), COUNT(act), SUM(likes) {rest}"))[0].split('|').next().unwrap(), want.len().to_string(), "{q}");
            ran += 1;
            with_rows += !want.is_empty() as usize;
            let first_written = if j.starts_with("FROM plain") { "plain" } else { "task" };
            moved += (first_read(&mut d, &q) != first_written) as usize;
        }
    }
    // The check means something only if joins were moved and rows came back.
    assert!(ran >= 80 && moved >= 30 && with_rows >= 30, "ran {ran}, moved {moved}, with rows {with_rows}");
}

/// As a real app's feed is written: inner joins, then a LEFT JOIN, the filter on the second table.
#[test]
fn left_joins_after_the_inner_joins_stay_in_place() {
    let mut d = db();
    tables(&mut d, 60);
    let cols = ["tid", "pid", "score", "xid", "note"];
    let mut tried = 0;
    for code in ["c0", "c1", "c3", "c7", "none"] {
        for left in ["LEFT JOIN plain x ON x.xuid = t.tuid", "LEFT JOIN plain x ON x.xuid = t.tuid AND x.note = 'n1'", "LEFT JOIN plain x ON x.xuid = s.suid LEFT JOIN pts p2 ON p2.puid = x.xuid"] {
            for extra in ["", " AND x.xid IS NULL", " AND t.likes > 1"] {
                let rest = format!("FROM task t JOIN pts p ON t.tuid = p.puid JOIN sums s ON s.suid = t.tuid {left} WHERE s.code = '{code}'{extra}");
                let q = format!("SELECT t.tid, p.pid, p.score, x.xid, x.note {rest}");
                assert_eq!(first_read(&mut d, &q), "sums", "{}", plan(&mut d, &q));
                // SELECT * heads two columns `pid` when pts is joined twice: the first is p's.
                assert_eq!(sorted(&mut d, &q), by_star(&mut d, &cols, &rest), "{q}");
                tried += 1;
            }
        }
    }
    assert_eq!(tried, 45);
    // Some of them give rows, and some rows have nothing on the LEFT side.
    let (mut matched, mut empty) = (0, 0);
    for c in 0..21 {
        for on in ["", " AND x.note = 'n1'"] {
            let q = format!("SELECT t.tid, x.xid FROM task t JOIN pts p ON t.tuid = p.puid JOIN sums s ON s.suid = t.tuid LEFT JOIN plain x ON x.xuid = t.tuid{on} WHERE s.code = 'c{c}'");
            assert_eq!(first_read(&mut d, &q), "sums");
            let rows = sorted(&mut d, &q);
            assert_eq!(rows, by_star(&mut d, &["tid", "xid"], q.split_once(" FROM ").map(|(_, r)| format!("FROM {r}")).unwrap().as_str()), "{q}");
            empty += rows.iter().filter(|r| r.ends_with("|NULL")).count();
            matched += rows.iter().filter(|r| !r.ends_with("|NULL")).count();
        }
    }
    assert!(matched > 3 && empty > 3, "{matched} rows with a match, {empty} without");
    // An inner join written after a LEFT JOIN is left as written.
    let q = "SELECT t.tid FROM task t LEFT JOIN plain x ON x.xuid = t.tuid JOIN sums s ON s.suid = t.tuid WHERE s.code = 'c3'";
    assert_eq!(first_read(&mut d, q), "task");
}

/// Rows read, as EXPLAIN ANALYZE counts them.
fn read(d: &mut Db, q: &str) -> u64 {
    let l = ok(d, &format!("EXPLAIN ANALYZE {q}")).rows().last().unwrap()[0].to_string();
    l.split(" rows given, ").nth(1).and_then(|x| x.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{l}"))
}

/// As the first half of a real app's feed: an inner join whose
/// other side is empty reads none of the first table.
#[test]
fn an_inner_join_with_an_empty_side_reads_no_more() {
    let mut d = db();
    tables(&mut d, 60);
    let n: u64 = sorted(&mut d, "SELECT COUNT(*) FROM task")[0].parse().unwrap();
    assert_eq!(n, 60);
    // A query in FROM that finds nothing, joined by a hash table.
    let q = "SELECT t.tid FROM task t JOIN (SELECT puid FROM pts WHERE score < 0) x ON x.puid = t.tuid";
    assert!(sorted(&mut d, q).is_empty());
    assert_eq!(read(&mut d, q), sorted(&mut d, "SELECT COUNT(*) FROM pts")[0].parse::<u64>().unwrap(), "only pts is read");
    // A table none of whose rows pass, joined with no key between them.
    let q = "SELECT t.tid FROM task t JOIN plain x ON x.xid = x.xid + 1";
    assert!(sorted(&mut d, q).is_empty());
    assert_eq!(read(&mut d, q), 60, "only plain is read");
    // Both at once, with a LEFT JOIN between, as the procedure has it.
    let q = "SELECT t.tid, r.puid FROM task t JOIN plain u ON u.xid = u.xid + 1 LEFT JOIN sums s ON s.suid = t.tuid JOIN (SELECT puid FROM pts WHERE score < 0) r ON r.puid = t.tuid";
    assert!(sorted(&mut d, q).is_empty());
    assert!(read(&mut d, q) <= 60, "{}", read(&mut d, q));
    // A LEFT JOIN keeps its left rows when the right side is empty.
    let q = "SELECT t.tid, x.puid FROM task t LEFT JOIN (SELECT puid FROM pts WHERE score < 0) x ON x.puid = t.tuid";
    let rows = sorted(&mut d, q);
    assert_eq!(rows.len(), 60);
    assert!(rows.iter().all(|r| r.ends_with("|NULL")));
    let q = "SELECT t.tid, x.xid FROM task t LEFT JOIN plain x ON x.xid = x.xid + 1";
    assert_eq!(sorted(&mut d, q).len(), 60);
    // And with rows on the other side, the join is the join.
    assert_eq!(sorted(&mut d, "SELECT COUNT(*) FROM task t JOIN (SELECT puid FROM pts WHERE score >= 0) x ON x.puid = t.tuid"), sorted(&mut d, "SELECT COUNT(*) FROM task t JOIN pts x ON x.puid = t.tuid"));
    assert_ne!(sorted(&mut d, "SELECT COUNT(*) FROM task t JOIN pts x ON x.puid = t.tuid"), ["0"]);
}

/// A hash join with a few rows on its left gives the rows it gives with many:
/// the same query with 1 to 9 left rows, against the rows worked out one pair at a time.
#[test]
fn a_hash_join_with_few_left_rows_gives_the_same_rows() {
    let mut d = db();
    tables(&mut d, 60);
    // plain.xuid and task.tuid have no index between them: a hash join either way.
    ok(&mut d, "CREATE TABLE mixed (k VARCHAR(8), n INT, dnum DECIMAL(6,2))");
    ok(&mut d, "INSERT INTO mixed (k, n, dnum) VALUES ('u1', 1, 1.00), ('u2', 2, 2.50), (NULL, 3, 3.00), ('U1', 4, 4.00), ('u1', NULL, 1.0), ('u7', 7, 7.00), ('u9', 2, 2.00), ('u11', 1, 1.00), ('u30', 3, NULL)");
    ok(&mut d, "CREATE TABLE other (a VARCHAR(8), b INT, c DECIMAL(6,2), note VARCHAR(8))");
    for i in 0..80 {
        let a = if i % 9 == 0 { "NULL".to_string() } else { format!("'u{}'", i % 13) };
        let b = if i % 7 == 0 { "NULL".to_string() } else { (i % 8).to_string() };
        ok(&mut d, &format!("INSERT INTO other (a, b, c, note) VALUES ({a}, {b}, {}.{}0, 'n{}')", i % 8, (i % 2) * 5, i % 3));
    }
    let mut tried = 0;
    for left in 0..=9 {
        for on in ["x.a = m.k", "x.a = m.k AND x.note <> 'n0'", "x.b = m.n", "x.c = m.dnum", "x.b = m.dnum", "x.c = m.n", "x.b = m.n AND x.a = m.k"] {
            // The right side as a table (read with the left row's values as conditions
            // when there are few left rows) and as a query (compared row by row).
            for (kind, right) in [("JOIN", "other"), ("LEFT JOIN", "other"), ("JOIN", "(SELECT * FROM other)"), ("LEFT JOIN", "(SELECT * FROM other WHERE note <> 'zz')")] {
                let q = format!("SELECT m.id, x.id, x.note FROM (SELECT * FROM mixed ORDER BY id LIMIT {left}) m {kind} {right} x ON {on}");
                let p = plan(&mut d, &q);
                assert!(p.contains("hash table"), "{q}\n{p}");
                // One pair at a time: every left row beside every right row, kept by the same condition.
                let mut want = sorted(&mut d, &format!("SELECT m.id, x.id, x.note FROM (SELECT * FROM mixed ORDER BY id LIMIT {left}) m JOIN other x WHERE {on}"));
                if kind == "LEFT JOIN" {
                    let matched: std::collections::BTreeSet<String> = want.iter().map(|r| r.split('|').next().unwrap().to_string()).collect();
                    for id in 1..=left {
                        if !matched.contains(&id.to_string()) {
                            want.push(format!("{id}|NULL|NULL"));
                        }
                    }
                    want.sort();
                }
                assert_eq!(sorted(&mut d, &q), want, "{q}");
                tried += 1;
            }
        }
    }
    assert_eq!(tried, 280);
    // Some of these find rows, with few left rows and with many.
    assert!(!sorted(&mut d, "SELECT m.id FROM (SELECT * FROM mixed ORDER BY id LIMIT 2) m JOIN other x ON x.a = m.k").is_empty());
    assert!(!sorted(&mut d, "SELECT m.id FROM (SELECT * FROM mixed ORDER BY id LIMIT 2) m JOIN other x ON x.c = m.n").is_empty());
    assert!(!sorted(&mut d, "SELECT m.id FROM (SELECT * FROM mixed ORDER BY id LIMIT 9) m JOIN other x ON x.b = m.dnum").is_empty());
    // With one left row, the 80 rows of `other` are looked at and only those that match are built:
    // the same rows read, and the same rows given, as with the query on the right.
    let q = "SELECT m.id, x.id FROM (SELECT * FROM mixed ORDER BY id LIMIT 1) m JOIN other x ON x.a = m.k";
    assert_eq!(read(&mut d, q), 9 + 80);
    // No left rows: the right table isn't read at all.
    assert_eq!(read(&mut d, "SELECT m.id, x.id FROM (SELECT * FROM mixed WHERE n > 100) m JOIN other x ON x.a = m.k"), 9);
    assert_eq!(read(&mut d, "SELECT m.id, x.id FROM (SELECT * FROM mixed WHERE n > 100) m LEFT JOIN other x ON x.a = m.k"), 9);
}
