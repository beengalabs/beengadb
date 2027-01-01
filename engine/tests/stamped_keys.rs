//! A column a change moves without naming it (ON UPDATE CURRENT_TIMESTAMP, or
//! worked out from others) is looked at like one it names: by the rule of a
//! foreign key and of a unique index, whichever way the change is made.

use beenga_engine::sql::{parse, shaped};
use beenga_engine::turns::Turns;
use beenga_engine::{Db, Error, Output};

/// Beside others if it can go so, or with the database alone.
fn run(db: &Turns<Db>, sql: &str) -> Result<Output, Error> {
    match shaped(sql) {
        Some(s) => {
            let small = db.small().unwrap().small(1, &s.stmt, Some(&s.fill));
            small.unwrap_or_else(|| db.alone().unwrap().run_kept(1, s.stmt, false, Some(&s.fill)))
        }
        None => db.alone().unwrap().run_as(1, parse(sql).unwrap().remove(0), false),
    }
}

fn ok(db: &Turns<Db>, sql: &str) -> Output {
    run(db, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

const WAYS: [&str; 5] = [
    "UPDATE c SET n = 7 WHERE id = 1",
    "UPDATE c SET n = n + 1 WHERE id = 1",
    "UPDATE c SET n = 7",
    "UPDATE c SET n = n + 1",
    "UPDATE c SET n = n + 1 WHERE n > 0",
];

fn refused(child: &str, start: &str, code: u16) {
    for open in [false, true] {
        for way in WAYS {
            let db = Turns::new(Db::in_memory());
            for s in ["CREATE TABLE p (v INT NOT NULL UNIQUE, at TIMESTAMP NOT NULL UNIQUE)", "INSERT INTO p (v, at) VALUES (2, '2000-01-01 00:00:00'), (3, '2001-01-01 00:00:00')", child, start] {
                ok(&db, s);
            }
            // The same statement before, so that its plan is kept: it finds no row.
            for _ in 0..3 {
                if way.contains("WHERE") {
                    ok(&db, &way.replace("id = 1", "id = 9").replace("n > 0", "n > 900"));
                }
            }
            let was = ok(&db, "SELECT * FROM c ORDER BY id");
            if open {
                ok(&db, "BEGIN");
            }
            let mut r = run(&db, way);
            if open && r.is_ok() {
                r = run(&db, "COMMIT");
            }
            assert!(matches!(r, Err(Error::Key(c, _)) if c == code), "{child}: {way}, in a transaction: {open}: {r:?}");
            if open {
                ok(&db, "ROLLBACK");
            }
            assert_eq!(ok(&db, "SELECT * FROM c ORDER BY id"), was, "{way}");
        }
    }
}

#[test]
fn a_stamped_foreign_key_is_looked_up() {
    refused("CREATE TABLE c (n INT NOT NULL, at TIMESTAMP NOT NULL ON UPDATE CURRENT_TIMESTAMP, FOREIGN KEY (at) REFERENCES p (at))", "INSERT INTO c (n, at) VALUES (1, '2000-01-01 00:00:00')", 1452);
}

#[test]
fn a_stamped_unique_value_is_given_once() {
    // Two rows changed at once get the same time.
    for way in ["UPDATE c SET n = 7", "UPDATE c SET n = n + 1"] {
        let db = Turns::new(Db::in_memory());
        ok(&db, "CREATE TABLE c (n INT NOT NULL, at TIMESTAMP NOT NULL ON UPDATE CURRENT_TIMESTAMP UNIQUE)");
        ok(&db, "INSERT INTO c (n, at) VALUES (1, '2000-01-01 00:00:00'), (1, '2001-01-01 00:00:00')");
        let r = run(&db, way);
        assert!(matches!(r, Err(Error::Key(1062, _))), "{way}: {r:?}");
        db.read().unwrap().check_indexes().unwrap();
    }
}
