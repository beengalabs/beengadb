//! Tries to make a kept plan give what the statement by itself doesn't: every
//! ordered pair of values for a text, so each one gets to be the first.
//! It found the digits of ROUND.
use beenga_engine::*;

fn db(keeping: bool) -> Db {
    let mut d = Db::in_memory();
    d.set_keeping(keeping);
    for s in [
        "CREATE TABLE t (grp INT, price DECIMAL(8,2), n INT, name VARCHAR(40), out1 VARCHAR(60))",
        "INSERT INTO t (grp, price, n, name) VALUES (1, 1.25, 3, 'a'), (1, NULL, 4, 'b'), (2, 7.50, NULL, 'a%'), (2, 0.05, 0, ''), (3, NULL, 9, NULL)",
        "CREATE TABLE u (tid INT, v INT, w DECIMAL(8,3), KEY u_t (tid))",
        "INSERT INTO u (tid, v, w) VALUES (1, 1, 1.125), (1, 2, 2.5), (2, 1, NULL), (4, 9, 0.001)",
    ] {
        d.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    d
}

fn with(text: &str, values: &[&str]) -> String {
    let mut parts = text.split("{}");
    let mut out = parts.next().unwrap().to_string();
    for (p, v) in parts.zip(values) {
        out.push_str(v);
        out.push_str(p);
    }
    out
}

fn said(r: Result<Output, Error>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("error: {e}"),
    }
}

const N: &[&[&str]] = &[&["0"], &["1"], &["2"], &["3"]];

const TEXTS: &[(&str, &[&[&str]])] = &[
    // The digits ROUND and TRUNCATE are given decide a type.
    ("UPDATE t SET out1 = COALESCE(ROUND(price, {}), 0)", N),
    ("UPDATE t SET out1 = IFNULL(TRUNCATE(price, {}), 0)", N),
    ("UPDATE t SET out1 = IF(price IS NULL, 1, ROUND(price, {})) + 0", N),
    ("UPDATE t SET out1 = GREATEST(ROUND(price, {}), 1)", N),
    ("UPDATE t SET out1 = CASE WHEN price IS NULL THEN 1 ELSE ROUND(price, {}) END * 1", N),
    ("SELECT id FROM t WHERE CONCAT(COALESCE(ROUND(price, {}), 0)) = '0' ORDER BY id", N),
    ("SELECT id FROM t WHERE CONCAT(COALESCE(ROUND(price, {}), 0), 'x') LIKE '0.0%' ORDER BY id", N),
    ("SELECT grp FROM t GROUP BY grp HAVING CONCAT(SUM(COALESCE(ROUND(price, {}), 0))) LIKE '%.%' ORDER BY grp", N),
    ("SELECT grp FROM t GROUP BY grp HAVING CONCAT(AVG(IF(price IS NULL, 1, ROUND(price, {})))) LIKE '%0' ORDER BY grp", N),
    ("DELETE FROM u WHERE CONCAT(COALESCE(ROUND(w, {}), 0)) = '0'", N),
    // Values equal in one statement and not in another.
    ("SELECT grp FROM t GROUP BY grp HAVING SUM(IF(n > {}, 1, 0)) > 0 AND SUM(IF(n > {}, 1, 0)) < 2 ORDER BY grp", &[&["3", "3"], &["3", "8"], &["0", "3"]]),
    ("SELECT id FROM t WHERE n = {} AND n = {} ORDER BY id", &[&["3", "3"], &["3", "4"], &["4", "3"]]),
    ("SELECT id FROM t WHERE id = {} AND id = {}", &[&["1", "1"], &["1", "2"]]),
    ("SELECT id FROM t WHERE n > {} AND n > {} ORDER BY id", &[&["3", "0"], &["0", "3"], &["3", "3"]]),
    // The edges of numbers.
    ("SELECT id FROM t WHERE n > -{} ORDER BY id", &[&["9223372036854775807"], &["9223372036854775808"], &["0"], &["1"]]),
    ("SELECT id FROM t WHERE n > - -{} ORDER BY id", &[&["1"], &["5"]]),
    ("SELECT id FROM t ORDER BY id LIMIT {}", &[&["0"], &["9223372036854775807"], &["9223372036854775808"], &["18446744073709551615"], &["99999999999999999999"], &["2"]]),
    ("SELECT id FROM t ORDER BY id LIMIT {} OFFSET {}", &[&["2", "0"], &["9223372036854775807", "1"], &["1", "9223372036854775807"]]),
    ("SELECT id FROM t WHERE price = {} ORDER BY id", &[&["1.25"], &["7.50"], &["99999999999999999999.99"], &[".05"], &["1."]]),
    // Texts.
    ("SELECT id FROM t WHERE name LIKE {} ORDER BY id", &[&["'a'"], &["'a%'"], &["'a\\%'"], &["''"], &["'%'"]]),
    ("SELECT id FROM t WHERE name = {} ORDER BY id", &[&["'a'"], &["''"], &["'0'"], &["'a@b.c'"], &["'\u{e9}'"]]),
    ("UPDATE t SET name = {}, n = {} WHERE id = {}", &[&["'x'", "'5'", "1"], &["'x'", "'no'", "1"], &["'5'", "''", "2"]]),
    // Joins, subqueries, and dates.
    ("SELECT t.id, u.v FROM u JOIN t ON t.id = u.tid AND u.v = {} WHERE t.grp = {} ORDER BY t.id, u.v", &[&["1", "1"], &["2", "1"], &["1", "2"]]),
    ("SELECT t.id FROM t JOIN u ON u.w = ROUND(t.price, {}) ORDER BY t.id", N),
    ("SELECT id FROM t WHERE COALESCE((SELECT SUM(v) FROM u WHERE tid = t.id AND v < {}), {}) = {} ORDER BY id", &[&["5", "0", "0"], &["2", "0", "1"], &["0", "3", "3"]]),
    ("SELECT id FROM t WHERE DATE_ADD('2026-01-31', INTERVAL {} MONTH) = {} ORDER BY id", &[&["1", "'2026-02-28'"], &["2", "'2026-03-31'"], &["0", "'x'"]]),
    ("SELECT id FROM t WHERE n / {} > {} ORDER BY id", &[&["0", "1"], &["1", "1"], &["2", "1"]]),
    ("SELECT id FROM t WHERE MOD(n, {}) = {} ORDER BY id", &[&["0", "1"], &["2", "1"], &["3", "0"]]),
    ("SELECT id FROM t WHERE NULLIF(n, {}) + {} > {} ORDER BY id", &[&["3", "0", "0"], &["4", "1", "4"]]),
    ("SELECT id FROM t WHERE SUBSTRING(name, {}, {}) = {} ORDER BY id", &[&["1", "1", "'a'"], &["0", "1", "''"], &["2", "5", "'%'"]]),
];

#[test]
fn whichever_values_come_first() {
    let mut wrong = Vec::new();
    let mut tried = 0;
    for (text, sets) in TEXTS {
        for first in *sets {
            for second in *sets {
                let (mut kept, mut fresh) = (db(true), db(false));
                for sql in [with(text, first), with(text, second)] {
                    tried += 1;
                    let (a, b) = (said(kept.execute(&sql)), said(fresh.execute(&sql)));
                    let all = |d: &mut Db| format!("{} {}", said(d.execute("SELECT * FROM t ORDER BY id")), said(d.execute("SELECT * FROM u ORDER BY id")));
                    if a != b || all(&mut kept) != all(&mut fresh) {
                        wrong.push(format!("first {first:?}: {sql}"));
                    }
                }
            }
        }
    }
    assert!(tried > 800, "{tried} statements tried");
    assert!(wrong.is_empty(), "{} differ:\n{}", wrong.len(), wrong.join("\n"));
}
