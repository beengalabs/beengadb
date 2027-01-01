//! A query's values are moved and looked at where they lie, not
//! copied. The answers are those worked out here by hand.

use beenga_engine::db::{Db, Paging};
use beenga_engine::log::Disk;
use beenga_engine::Flush;
use beenga_engine::sql::parse;
use beenga_engine::Output;

fn ok(d: &mut Db, q: &str) -> Output {
    let s = parse(q).unwrap_or_else(|e| panic!("{q}: {e}")).remove(0);
    d.run_as(1, s, false).unwrap_or_else(|e| panic!("{q}: {e}"))
}

fn rows(d: &mut Db, q: &str) -> Vec<String> {
    match ok(d, q) {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
        o => panic!("{q}: {o:?}"),
    }
}

/// (id, a, t): a in no order and with ties, t with ties too.
const DATA: [(u64, i64, &str); 7] = [(1, 3, "pear"), (2, 1, "fig"), (3, 3, "apple"), (4, 2, "fig"), (5, 1, "pear"), (6, 3, "pear"), (7, 2, "kiwi")];

fn shop() -> Db {
    filled(Db::in_memory())
}

fn filled(mut d: Db) -> Db {
    ok(&mut d, "CREATE TABLE f (a INT, t TEXT)");
    ok(&mut d, "CREATE TABLE sub IN f (n INT)");
    let l: Vec<String> = DATA.iter().map(|(_, a, t)| format!("({a}, '{t}')")).collect();
    ok(&mut d, &format!("INSERT INTO f (a, t) VALUES {}", l.join(",")));
    // Owned by f's rows out of order: stored by owner, given by id.
    ok(&mut d, "INSERT INTO sub (f_id, n) VALUES (5, 50), (1, 10), (5, 51), (2, 20), (1, 11)");
    d
}

/// A column given twice, sorted by and given, or given in another order.
#[test]
fn a_column_used_more_than_once_is_there_each_time() {
    let mut d = shop();
    let f = |g: &dyn Fn(&(u64, i64, &str)) -> String| DATA.iter().map(g).collect::<Vec<_>>();
    assert_eq!(rows(&mut d, "SELECT t, t, a, t FROM f"), f(&|(_, a, t)| format!("{t}|{t}|{a}|{t}")));
    assert_eq!(rows(&mut d, "SELECT a, id, a FROM f WHERE id BETWEEN 2 AND 4"), ["1|2|1", "3|3|3", "2|4|2"]);
    let mut by: Vec<_> = DATA.to_vec();
    by.sort_by(|x, y| x.2.cmp(y.2).then(y.1.cmp(&x.1)));
    let want: Vec<String> = by.iter().map(|(i, _, t)| format!("{i}|{t}")).collect();
    assert_eq!(rows(&mut d, "SELECT id, t FROM f ORDER BY t, a DESC"), want, "sorted by one that is given and one that isn't");
    assert_eq!(rows(&mut d, "SELECT t FROM f ORDER BY t, a DESC"), want.iter().map(|w| w.split('|').nth(1).unwrap().to_string()).collect::<Vec<_>>());
    let mut by: Vec<_> = DATA.to_vec();
    by.sort_by_key(|x| std::cmp::Reverse(x.1));
    assert_eq!(rows(&mut d, "SELECT id FROM f ORDER BY a DESC"), by.iter().map(|x| x.0.to_string()).collect::<Vec<_>>(), "ties stay as they came");
    // Something worked out beside a plain column that it reads.
    assert_eq!(rows(&mut d, "SELECT t, CONCAT(t, a), a + a FROM f WHERE id = 1"), ["pear|pear3|6"]);
}

#[test]
fn distinct_gives_each_row_once_where_it_was_first_met() {
    let mut d = shop();
    assert_eq!(rows(&mut d, "SELECT DISTINCT t FROM f"), ["pear", "fig", "apple", "kiwi"]);
    assert_eq!(rows(&mut d, "SELECT DISTINCT a, t FROM f"), ["3|pear", "1|fig", "3|apple", "2|fig", "1|pear", "2|kiwi"]);
    assert_eq!(rows(&mut d, "SELECT DISTINCT t FROM f ORDER BY t DESC"), ["pear", "kiwi", "fig", "apple"]);
    assert_eq!(rows(&mut d, "SELECT DISTINCT a + 0 FROM f"), ["3", "1", "2"]);
    assert_eq!(rows(&mut d, "SELECT DISTINCT t, t FROM f LIMIT 2"), ["pear|pear", "fig|fig"]);
}

/// Rows of a table inside another lie by owner, and are still given by id:
/// in memory, and from the page file, which is read in the order it lies.
#[test]
fn owned_rows_come_by_id() {
    let dir = std::env::temp_dir().join(format!("beenga-lifted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || {
        let log = dir.join("db.log");
        Db::open_paged(Paging { cache: 1 << 20, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0
    };
    let mut d = filled(open());
    ok(&mut d, "CHECKPOINT");
    drop(d);
    for mut d in [shop(), open()] {
        assert_eq!(rows(&mut d, "SELECT id, n FROM sub"), ["1|50", "2|10", "3|51", "4|20", "5|11"]);
        assert_eq!(rows(&mut d, "SELECT id, n FROM sub WHERE id BETWEEN 2 AND 4"), ["2|10", "3|51", "4|20"]);
        assert_eq!(rows(&mut d, "SELECT id FROM f WHERE a = 3"), ["1", "3", "6"]);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Conditions and sums, against the same worked out here, with NULLs,
/// numbers of each kind and the largest there are.
#[test]
fn conditions_and_sums_are_exact() {
    let mut d = Db::in_memory();
    ok(&mut d, "CREATE TABLE n (b BIGINT, e DECIMAL(12,2), t TEXT)");
    let big = i64::MAX;
    let v: Vec<Option<i64>> = vec![Some(big), Some(big), None, Some(-5), Some(big), Some(0), Some(i64::MIN), Some(7), Some(i64::MIN), Some(-5)];
    for (i, b) in v.iter().enumerate() {
        let b = b.map_or("NULL".into(), |x| x.to_string());
        ok(&mut d, &format!("INSERT INTO n (b, e, t) VALUES ({b}, {}.25, '{i}')", i as i64 - 4));
    }
    let sum = |f: &dyn Fn(i64) -> bool| v.iter().flatten().filter(|x| f(**x)).map(|x| *x as i128).sum::<i128>().to_string();
    // `+ 0` and the bounds keep the kept totals out of it.
    for (q, w) in [
        ("SELECT SUM(b) FROM n WHERE id >= 1 AND t <> ''", sum(&|_| true)),
        ("SELECT SUM(b) FROM n WHERE b > 0 AND t <> ''", sum(&|x| x > 0)),
        ("SELECT SUM(b) FROM n WHERE b BETWEEN -5 AND 7 AND t <> ''", sum(&|x| (-5..=7).contains(&x))),
        ("SELECT SUM(b) FROM n WHERE b NOT BETWEEN -5 AND 7 AND t <> ''", sum(&|x| !(-5..=7).contains(&x))),
        ("SELECT SUM(b) FROM n WHERE b IN (7, -5) AND t <> ''", sum(&|x| x == 7 || x == -5)),
        ("SELECT COUNT(*) FROM n WHERE b IS NULL AND t <> ''", "1".into()),
        ("SELECT COUNT(*) FROM n WHERE b < 7.5 AND t <> ''", "6".into()),
        ("SELECT COUNT(*) FROM n WHERE t LIKE '%' AND b = '7'", "1".into()),
        // -4.25, -3.25, -2.25, -1.25 (-11.00), then 0.25 to 5.25 (16.50).
        ("SELECT SUM(e) FROM n WHERE t <> ''", "5.50".into()),
        ("SELECT SUM(b * 0 + e) FROM n WHERE b = 0 OR b = 7", "4.50".into()),
        // Whole numbers and cents in one sum: three ones, then -1.25, 0.25, 1.25 to 5.25.
        ("SELECT SUM(CASE WHEN id < 4 THEN 1 ELSE e END) FROM n WHERE t <> ''", "18.25".into()),
        ("SELECT SUM(DISTINCT b) FROM n WHERE b < 100 AND b > -100 AND t <> ''", "2".into()),
    ] {
        assert_eq!(rows(&mut d, q), [w], "{q}");
    }
    // Numbers kept as text have as many decimals as each was written with.
    ok(&mut d, "CREATE TABLE m (t TEXT)");
    ok(&mut d, "INSERT INTO m (t) VALUES ('1'), ('2.25'), ('3'), ('0.5')");
    assert_eq!(rows(&mut d, "SELECT SUM(t) FROM m WHERE t <> ''"), ["6.75"]);
    // Past what a sum adds the short way (2 to the 96th), and past what a number holds.
    ok(&mut d, "CREATE TABLE w (x DECIMAL(38,0), t TEXT)");
    let x: i128 = 60_000_000_000_000_000_000_000_000_000_000_000_000;
    ok(&mut d, &format!("INSERT INTO w (x, t) VALUES (1, 'a'), ({x}, 'a'), (-{x}, 'a'), (5, 'a'), ({x}, 'b'), ({x}, 'b')"));
    assert_eq!(rows(&mut d, "SELECT SUM(x + 0) FROM w WHERE t = 'a'"), ["6"]);
    let over = d.run_as(1, parse("SELECT SUM(x + 0) FROM w WHERE t = 'b'").unwrap().remove(0), false);
    assert!(over.is_err(), "too large is refused, not wrong: {over:?}");
}

/// Conditions a scan can take and ones it can't, alone and together.
#[test]
fn every_condition_is_asked() {
    let mut d = shop();
    let ids = |d: &mut Db, w: &str| rows(d, &format!("SELECT id FROM f WHERE {w} ORDER BY id")).join(",");
    for (w, want) in [
        ("a = 3", "1,3,6"),
        ("a = 3 AND t = 'pear'", "1,6"),
        ("a = 3 AND id IN (SELECT f_id FROM sub)", "1"),
        ("a = 3 AND 1 = 0", ""),
        ("1 = 1 AND t = 'fig'", "2,4"),
        ("(a = 3 AND t = 'apple') OR a = 1", "2,3,5"),
        ("EXISTS (SELECT 1 FROM sub WHERE f_id = f.id) AND a < 3 AND t <> 'fig'", "5"),
        ("NULL", ""),
        ("a > 1 AND NULL", ""),
    ] {
        assert_eq!(ids(&mut d, w), want, "{w}");
        // The rows UPDATE finds are the same.
        let n = if want.is_empty() { 0 } else { want.split(',').count() as u64 };
        match ok(&mut d, &format!("UPDATE f SET a = a WHERE {w}")) {
            Output::Done { matched, .. } => assert_eq!(matched, n, "UPDATE {w}"),
            o => panic!("{o:?}"),
        }
    }
}
