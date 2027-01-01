//! Kept totals, while the changes of several open transactions cancel out.

use beenga_engine::sql::parse;
use beenga_engine::{Db, Output};

fn run(d: &mut Db, conn: u64, sql: &str) -> Output {
    d.run_as(conn, parse(sql).unwrap().remove(0), false).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn seen(d: &mut Db) -> String {
    match run(d, 9, "SELECT COUNT(*), SUM(n) FROM t") {
        Output::Rows { rows, .. } => rows[0].iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" "),
        o => panic!("{o:?}"),
    }
}

/// One adds a row and another takes one like it away: together they change
/// nothing. A third commits, then each ends its own way. What others read of
/// the totals must be what is committed, at every step.
#[test]
fn changes_that_cancel_out_are_not_forgotten() {
    for (one, two) in [("ROLLBACK", "COMMIT"), ("COMMIT", "ROLLBACK"), ("COMMIT", "COMMIT"), ("ROLLBACK", "ROLLBACK")] {
        let mut d = Db::in_memory();
        run(&mut d, 0, "CREATE TABLE t (n INT NOT NULL)");
        run(&mut d, 0, "INSERT INTO t (n) VALUES (5),(1),(2)");
        for c in 1..=3 {
            run(&mut d, c, "BEGIN");
        }
        run(&mut d, 1, "INSERT INTO t (n) VALUES (5)");
        run(&mut d, 2, "DELETE FROM t WHERE id = 1");
        run(&mut d, 3, "UPDATE t SET n = 3 WHERE id = 2");
        assert_eq!(seen(&mut d), "3 8");
        run(&mut d, 3, "COMMIT");
        assert_eq!(seen(&mut d), "3 10");
        run(&mut d, 1, one);
        let (mut rows, mut sum) = (3, 10);
        if one == "COMMIT" {
            (rows, sum) = (rows + 1, sum + 5);
        }
        assert_eq!(seen(&mut d), format!("{rows} {sum}"), "the first: {one}");
        run(&mut d, 2, "INSERT INTO t (n) VALUES (7)");
        assert_eq!(seen(&mut d), format!("{rows} {sum}"), "the first: {one}, the second still open");
        run(&mut d, 2, two);
        if two == "COMMIT" {
            sum += 2;
        }
        assert_eq!(seen(&mut d), format!("{rows} {sum}"), "the first: {one}, the second: {two}");
        d.check_kept().unwrap();
    }
}
