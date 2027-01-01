//! An UPDATE in a transaction that finds a row with the new values already
//! holds the row, as MySQL and PostgreSQL do: until the transaction ends, no
//! one else changes it. Others' plain reads go on.
use beenga_engine::db::{Error, Output};
use beenga_engine::sql::{parse, shaped};
use beenga_engine::Db;

fn run(d: &mut Db, c: u64, sql: &str) -> Result<Output, Error> {
    let r = match shaped(sql) {
        Some(s) => d.run_kept(c, s.stmt, false, Some(&s.fill)),
        None => d.run_as(c, parse(sql).unwrap().remove(0), false),
    };
    if matches!(r, Err(Error::Blocked(_))) {
        d.stop_waiting(c);
    }
    r
}

#[track_caller]
fn ok(d: &mut Db, c: u64, sql: &str) -> Output {
    run(d, c, sql).unwrap_or_else(|e| panic!("connection {c}: {sql}: {e}"))
}

#[track_caller]
fn waits(d: &mut Db, c: u64, sql: &str) {
    match run(d, c, sql) {
        Err(Error::Blocked(on)) => assert_eq!(on, [1], "{sql}"),
        r => panic!("{sql} didn't wait: {r:?}"),
    }
}

/// 200 notes under person 1, each with k = 3; note 300 under person 2.
fn fresh() -> Db {
    let mut d = Db::in_memory();
    ok(&mut d, 0, "CREATE TABLE person (k INT)");
    ok(&mut d, 0, "CREATE TABLE note IN person (k INT, code INT UNIQUE)");
    ok(&mut d, 0, "INSERT INTO person (id, k) VALUES (1, 1), (2, 1)");
    let l: Vec<String> = (1..=200).map(|i| format!("({i}, 1, 3, {i})")).collect();
    ok(&mut d, 0, &format!("INSERT INTO note (id, person_id, k, code) VALUES {}, (300, 2, 3, 300)", l.join(",")));
    d
}

/// Every way an UPDATE can find note 7 and leave it as it is.
const SAME: [&str; 8] = [
    "UPDATE note SET k = 3 WHERE id = 7",
    "UPDATE note SET person_id = 1 WHERE id = 7",
    "UPDATE note SET k = 3 WHERE code = 7",
    "UPDATE note SET k = 3 WHERE id IN (5, 7)",
    "UPDATE note SET k = 3 WHERE person_id = 1",
    "UPDATE note SET k = 3",
    "UPDATE note n JOIN person p ON n.person_id = p.id SET n.k = 3 WHERE n.id = 7",
    "INSERT INTO note (id, person_id, k, code) VALUES (7, 1, 9, 7) ON DUPLICATE KEY UPDATE k = 3",
];

#[test]
fn a_row_left_as_it_was_is_held() {
    for sql in SAME {
        // Twice before: by the plan made for it, then by the one kept.
        for before in 0..3 {
            let mut d = fresh();
            for _ in 0..before {
                ok(&mut d, 1, sql);
            }
            ok(&mut d, 1, "BEGIN");
            let Output::Done { affected, matched, .. } = ok(&mut d, 1, sql) else { panic!() };
            assert!(affected == 0 && matched > 0, "{sql}: {affected} {matched}");
            for other in [
                "UPDATE note SET k = 9 WHERE id = 7",
                "UPDATE note SET k = k + 1 WHERE id = 7",
                "UPDATE note SET person_id = 2 WHERE id = 7",
                "UPDATE note SET k = 9 WHERE person_id = 1",
                "DELETE FROM note WHERE id = 7",
                "DELETE FROM person WHERE id = 1",
            ] {
                waits(&mut d, 2, other);
            }
            // Reads don't wait, and it can go on itself.
            assert_eq!(ok(&mut d, 2, "SELECT k, person_id FROM note WHERE id = 7").rows().len(), 1);
            assert_eq!(ok(&mut d, 2, "SELECT COUNT(*) FROM note WHERE k = 3").rows().len(), 1);
            if !sql.ends_with("SET k = 3") {
                ok(&mut d, 2, "UPDATE note SET k = 9 WHERE id = 300");
            }
            ok(&mut d, 1, "UPDATE note SET k = 4 WHERE id = 7");
            ok(&mut d, 1, if before == 1 { "ROLLBACK" } else { "COMMIT" });
            ok(&mut d, 2, "UPDATE note SET person_id = 2, k = 9 WHERE id = 7");
        }
    }
}

/// Another's addition to the row, not yet committed: the UPDATE waits for it.
#[test]
fn it_waits_for_what_others_hold() {
    for first in ["UPDATE note SET k = k + 1 WHERE id = 7", "UPDATE note SET k = 3 WHERE id = 7", "UPDATE note SET k = 8 WHERE id = 7"] {
        for before in 0..3 {
            let mut d = fresh();
            for _ in 0..before {
                ok(&mut d, 0, "UPDATE note SET k = 3 WHERE id = 7");
            }
            ok(&mut d, 1, "BEGIN");
            ok(&mut d, 1, first);
            ok(&mut d, 2, "BEGIN");
            waits(&mut d, 2, "UPDATE note SET k = 3 WHERE id = 7");
            ok(&mut d, 1, "ROLLBACK");
            ok(&mut d, 2, "UPDATE note SET k = 3 WHERE id = 7");
        }
    }
}

/// A bulk rule not yet committed holds every row under its place: a row found
/// and left as it was there (NULL plus 3 is NULL) waits for it, as one changed would.
#[test]
fn a_row_left_as_it_was_meets_a_bulk_rule() {
    for (rule, id, meets) in [("UPDATE note SET k = k + 1", 300, true), ("UPDATE note SET k = k + 1 WHERE person_id = 1", 7, true), ("UPDATE note SET k = k + 1 WHERE person_id = 1", 300, false)] {
        let mut d = fresh();
        ok(&mut d, 0, "UPDATE note SET k = NULL WHERE id IN (7, 300)");
        ok(&mut d, 1, "BEGIN");
        ok(&mut d, 1, rule);
        assert_eq!(d.bulk_rules(), 1, "{rule}");
        ok(&mut d, 2, "BEGIN");
        let change = format!("UPDATE note SET k = k + 3 WHERE id = {id}");
        if meets {
            waits(&mut d, 2, &change);
        } else {
            ok(&mut d, 2, &change);
        }
    }
}
