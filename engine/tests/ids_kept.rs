//! An id is never given to a new row while a row has it.
use beenga_engine::sql::parse;
use beenga_engine::{Db, Error, Output};

fn try_(d: &mut Db, conn: u64, sql: &str) -> Result<Output, Error> {
    d.run_as(conn, parse(sql).unwrap().remove(0), false)
}
fn run(d: &mut Db, conn: u64, sql: &str) -> Output {
    try_(d, conn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// One puts a row in far ahead and takes it back; meanwhile another has put
/// one in below it. The ids given after must go round that one.
#[test]
fn a_rollback_gives_no_id_that_is_in_use() {
    let mut d = Db::in_memory();
    run(&mut d, 0, "CREATE TABLE t (n INT NOT NULL)");
    run(&mut d, 1, "BEGIN");
    run(&mut d, 1, "INSERT INTO t (id, n) VALUES (50, 1)");
    run(&mut d, 2, "INSERT INTO t (id, n) VALUES (3, 333)");
    run(&mut d, 1, "ROLLBACK");
    for n in 0..5 {
        run(&mut d, 3, &format!("INSERT INTO t (n) VALUES ({n})"));
    }
    match run(&mut d, 0, "SELECT COUNT(*), SUM(n = 333) FROM t") {
        Output::Rows { rows, .. } => assert_eq!(format!("{} {}", rows[0][0], rows[0][1]), "6 1", "a row was written over"),
        o => panic!("{o:?}"),
    }
}

/// A change of many rows at once looks at a foreign key it moves unnamed.
#[test]
fn a_stamped_foreign_key_is_looked_up_for_many() {
    for way in ["UPDATE c SET n = 7", "UPDATE c SET n = n + 1", "UPDATE c SET n = 7 WHERE id = 1"] {
        let mut d = Db::in_memory();
        for s in ["CREATE TABLE p (at TIMESTAMP NOT NULL UNIQUE)", "INSERT INTO p (at) VALUES ('2000-01-01 00:00:00')", "CREATE TABLE c (n INT NOT NULL, at TIMESTAMP NOT NULL ON UPDATE CURRENT_TIMESTAMP, FOREIGN KEY (at) REFERENCES p (at))", "INSERT INTO c (n, at) VALUES (1, '2000-01-01 00:00:00')"] {
            run(&mut d, 0, s);
        }
        let r = try_(&mut d, 0, way);
        assert!(matches!(r, Err(Error::Key(1452, _))), "{way}: {r:?}");
    }
}

/// An addition in a transaction, kept apart until COMMIT, moves the time of
/// the change too: that is looked at like any value of a foreign key.
#[test]
fn a_stamped_foreign_key_is_looked_up_for_an_addition() {
    let mut d = Db::in_memory();
    for s in ["CREATE TABLE p (at TIMESTAMP NOT NULL UNIQUE)", "INSERT INTO p (at) VALUES ('2000-01-01 00:00:00')", "CREATE TABLE c (n INT NOT NULL, at TIMESTAMP NOT NULL ON UPDATE CURRENT_TIMESTAMP, FOREIGN KEY (at) REFERENCES p (at))", "INSERT INTO c (n, at) VALUES (1, '2000-01-01 00:00:00')"] {
        run(&mut d, 0, s);
    }
    let mut kept = |id: u32, conn: u64| {
        let s = beenga_engine::sql::shaped(&format!("UPDATE c SET n = n + 1 WHERE id = {id}")).unwrap();
        d.run_kept(conn, s.stmt, false, Some(&s.fill))
    };
    for _ in 0..3 {
        kept(9, 0).unwrap();
    }
    drop(kept(9, 0));
    run(&mut d, 1, "BEGIN");
    let s = beenga_engine::sql::shaped("UPDATE c SET n = n + 1 WHERE id = 1").unwrap();
    let mut r = d.run_kept(1, s.stmt, false, Some(&s.fill));
    if r.is_ok() {
        r = try_(&mut d, 1, "COMMIT");
    }
    assert!(matches!(r, Err(Error::Key(1452, _))), "{r:?}");
}
