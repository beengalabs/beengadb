//! Plans kept beside a procedure's statements: whatever values its variables
//! hold, and whichever they held first, each statement gives what it gives
//! with no plan kept.
use beenga_engine::*;

const TABLES: &[&str] = &[
    "CREATE TABLE t (grp INT, price DECIMAL(8,2), n INT, name VARCHAR(40), day DATE, KEY t_grp (grp))",
    "INSERT INTO t (grp, price, n, name, day) VALUES (1, 1.25, 3, 'a', '2026-01-01'), (1, NULL, 4, 'b', '2026-02-01'), (2, 7.50, NULL, 'a%', NULL), (2, 0.05, 0, '', '2026-01-01'), (3, NULL, 9, NULL, '2025-12-31')",
    "CREATE TABLE u IN t (v INT)",
    "INSERT INTO u (t_id, v) VALUES (1, 1), (1, 2), (2, 1), (4, 9)",
];

fn db(keeping: bool, body: &str) -> Db {
    let mut d = Db::in_memory();
    d.set_keeping(keeping);
    for s in TABLES {
        d.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    d.execute(body).unwrap_or_else(|e| panic!("{body}: {e}"));
    d
}

/// Everything a CALL gives, and the tables after it.
fn call(d: &mut Db, args: &str) -> String {
    let sql = format!("CALL p({args})");
    let sql::Stmt::Call { name, args } = sql::parse(&sql).unwrap().remove(0) else { panic!("{sql}") };
    let said = match d.call_as(0, &name, &args) {
        Ok(all) => format!("{all:?}"),
        Err(e) => format!("error: {e}"),
    };
    let mut out = said;
    for q in ["SELECT * FROM t ORDER BY id", "SELECT * FROM u ORDER BY id"] {
        out += &format!("\n{:?}", d.execute(q).unwrap());
    }
    out
}

/// Of one procedure's SELECTs, UPDATEs and DELETEs: how many keep a plan.
struct Case {
    params: &'static str,
    body: &'static str,
    calls: &'static [&'static str],
    kept: usize,
}

const INTS: &[&str] = &["0", "1", "2", "3", "-1", "NULL"];

const CASES: &[Case] = &[
    Case { params: "a INT", body: "SELECT id, name FROM t WHERE id = a; SELECT id FROM t WHERE grp = a ORDER BY id; SELECT COUNT(*) FROM u WHERE t_id = a;", calls: INTS, kept: 3 },
    Case { params: "a INT", body: "SELECT id FROM t WHERE n > -a ORDER BY id; SELECT id FROM t WHERE n = a OR n IS NULL ORDER BY id;", calls: INTS, kept: 2 },
    Case { params: "a INT", body: "UPDATE t SET n = n + a, name = CONCAT(a, 'x') WHERE grp = a; DELETE FROM u WHERE t_id = a; UPDATE t SET n = COALESCE(a, 5) WHERE id = 1;", calls: INTS, kept: 3 },
    Case { params: "a INT, b INT", body: "SELECT id FROM t ORDER BY id LIMIT a OFFSET b; SELECT id FROM t WHERE id > b ORDER BY id DESC LIMIT a;", calls: &["1, 0", "0, 1", "2, 2", "5, 1", "-1, 0", "1, -1", "NULL, 0"], kept: 2 },
    // LIMIT's variables aren't numbered in the order the values are put in.
    Case { params: "a INT, b INT", body: "SELECT id FROM t ORDER BY id LIMIT b, a; SELECT id FROM (SELECT id FROM t WHERE grp >= a ORDER BY id LIMIT b) x WHERE id > a ORDER BY id;", calls: &["1, 0", "1, 3", "2, 2", "0, 4"], kept: 2 },
    // The digits of ROUND are read by the planner: no plan is kept.
    Case { params: "a INT", body: "UPDATE t SET name = CONCAT(COALESCE(ROUND(price, a), 0)); SELECT id FROM t WHERE CONCAT(IF(id = 1, 1, ROUND(price, a)) + 0) = '1.00' ORDER BY id;", calls: INTS, kept: 0 },
    // A variable in the SELECT list, GROUP BY or ORDER BY: none either.
    Case { params: "a INT", body: "SELECT id, a FROM t ORDER BY id; SELECT id FROM t ORDER BY a, id; SELECT a, COUNT(*) FROM t GROUP BY a;", calls: INTS, kept: 0 },
    Case { params: "a DECIMAL(8,3)", body: "SELECT id FROM t WHERE price > a ORDER BY id; UPDATE t SET price = price + a WHERE id = 1;", calls: &["1", "0.05", "7.5", "-1.255", "NULL"], kept: 2 },
    Case { params: "a DOUBLE", body: "SELECT id FROM t WHERE price > a ORDER BY id; SELECT id FROM t WHERE n / a > 1 ORDER BY id;", calls: &["1", "0", "0.5", "1e0", "NULL"], kept: 2 },
    Case { params: "a VARCHAR(40)", body: "SELECT id FROM t WHERE name = a; SELECT id FROM t WHERE name LIKE a ORDER BY id;", calls: &["'a'", "'a%'", "''", "'2026-01-01'", "'3'", "NULL"], kept: 2 },
    Case { params: "a VARCHAR(40)", body: "SELECT id FROM t WHERE day = a ORDER BY id;", calls: &["'2026-01-01'", "'2025-12-31'", "'a'", "NULL"], kept: 1 },
    Case { params: "a VARCHAR(40)", body: "SELECT id FROM t WHERE n = a ORDER BY id;", calls: &["'3'", "'9'", "'a'", "''", "NULL"], kept: 1 },
    Case { params: "a DATE", body: "SELECT id FROM t WHERE day = a ORDER BY id; SELECT id FROM t WHERE day >= DATE_ADD(a, INTERVAL 1 MONTH) ORDER BY id; UPDATE t SET day = a WHERE id = 3;", calls: &["'2026-01-01'", "'2025-12-31'", "NULL"], kept: 3 },
    Case { params: "a DATETIME", body: "SELECT id FROM t WHERE day <= a ORDER BY id;", calls: &["'2026-01-01 00:00:00'", "'2025-12-31 23:59:59'", "NULL"], kept: 1 },
    Case { params: "a BOOLEAN", body: "SELECT id FROM t WHERE (n > 3) = a ORDER BY id; SELECT id FROM t WHERE a ORDER BY id; SELECT id FROM t WHERE a AND n > 0 ORDER BY id;", calls: &["TRUE", "FALSE", "NULL"], kept: 3 },
    // What an EXISTS selects is never seen; what an IN or a value's query selects is.
    Case { params: "a INT", body: "SELECT id FROM t WHERE EXISTS (SELECT a FROM u WHERE t_id = t.id) ORDER BY id;", calls: INTS, kept: 1 },
    Case { params: "a INT", body: "SELECT id FROM t WHERE n IN (SELECT a FROM u) ORDER BY id; SELECT id FROM t WHERE n = (SELECT a FROM u LIMIT 1) ORDER BY id;", calls: INTS, kept: 0 },
    // INTO, and the variable it sets used by the next statement.
    Case { params: "a INT", body: "DECLARE k INT; SELECT COUNT(*) INTO k FROM u WHERE t_id = a; UPDATE t SET n = k WHERE id = a; SELECT id FROM t WHERE n = k ORDER BY id;", calls: INTS, kept: 3 },
    // The same variable at every place, in queries inside and in joins.
    Case { params: "a INT", body: "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.t_id = t.id AND v = a) AND grp IN (SELECT v FROM u WHERE v >= a) ORDER BY id; SELECT t.id, v FROM t JOIN u ON u.t_id = t.id AND v = a WHERE t.grp = a ORDER BY t.id, v; SELECT id FROM (SELECT id, n FROM t WHERE grp = a) x WHERE n > a ORDER BY id;", calls: INTS, kept: 3 },
];

#[test]
fn whatever_a_variable_held_first_each_call_gives_the_same() {
    let (mut wrong, mut tried) = (Vec::new(), 0);
    for c in CASES {
        let text = format!("CREATE PROCEDURE p({}) BEGIN {} END", c.params, c.body);
        for first in c.calls {
            for second in c.calls {
                let (mut kept, mut fresh) = (db(true, &text), db(false, &text));
                for args in [first, second, first] {
                    tried += 1;
                    if call(&mut kept, args) != call(&mut fresh, args) {
                        wrong.push(format!("first {first}: p({args}): {}", c.body));
                    }
                }
            }
        }
    }
    assert!(tried > 900, "{tried} calls tried");
    assert!(wrong.is_empty(), "{} differ:\n{}", wrong.len(), wrong.join("\n"));
}

/// The plans are kept, not made each time: as many as said above, on the
/// first call with values that aren't NULL, and none more on the next.
#[test]
fn a_procedures_statements_keep_their_plans() {
    for c in CASES {
        let mut d = db(true, &format!("CREATE PROCEDURE p({}) BEGIN {} END", c.params, c.body));
        let run = |d: &mut Db, args: &str| {
            let sql::Stmt::Call { name, args } = sql::parse(&format!("CALL p({args})")).unwrap().remove(0) else { panic!() };
            let _ = d.call_as(0, &name, &args);
        };
        run(&mut d, c.calls[0]);
        assert_eq!(d.kept_plans(), (c.kept, 0), "{}", c.body);
        run(&mut d, c.calls[1]);
        assert_eq!(d.kept_plans(), (c.kept, 0), "{} again", c.body);
    }
}

/// A name that is a column until the loop declares it, and a variable after.
#[test]
fn a_name_that_becomes_a_variable_is_one_from_then_on() {
    let text = "CREATE PROCEDURE p(a INT) BEGIN DECLARE i INT DEFAULT 0; WHILE i < 3 DO SELECT id FROM t WHERE grp = a AND n > 0 ORDER BY id; SELECT id FROM t WHERE grp = a AND id > a ORDER BY id; IF i = 0 THEN DECLARE n INT DEFAULT 5; END IF; IF i = 1 THEN DECLARE grp INT DEFAULT 1; END IF; SET i = i + 1; END WHILE; END";
    let (mut kept, mut fresh) = (db(true, text), db(false, text));
    for a in ["1", "2", "1", "NULL"] {
        assert_eq!(call(&mut kept, a), call(&mut fresh, a), "p({a})");
    }
}

/// Two calls that DECLARE different names: the same statement has as many
/// values of the same kinds in both, standing in other places.
#[test]
fn which_names_are_variables_is_part_of_what_is_kept() {
    let text = "CREATE PROCEDURE p(a INT) BEGIN IF a = 1 THEN DECLARE n INT DEFAULT 3; ELSE DECLARE grp INT DEFAULT 3; END IF; SELECT id FROM t WHERE grp = 3 AND n = 3 ORDER BY id; END";
    for calls in [["1", "2", "1"], ["2", "1", "2"]] {
        let (mut kept, mut fresh) = (db(true, text), db(false, text));
        let said = calls.map(|a| {
            let k = call(&mut kept, a);
            assert_eq!(k, call(&mut fresh, a), "p({a}) of {calls:?}");
            k
        });
        assert_ne!(said[0], said[1], "the two calls should find different rows");
    }
}

/// An @variable takes a value of any kind, so one statement meets several:
/// each kind has a plan of its own, as each settles the type of what it is in.
#[test]
fn a_variable_of_another_kind_gets_another_plan() {
    let text = "CREATE PROCEDURE p() BEGIN UPDATE t SET name = CONCAT(IF(id = 1, 1, @v) + 0); SELECT id FROM t WHERE CONCAT(COALESCE(@v, 1)) = name ORDER BY id; SELECT id FROM t WHERE n > @v OR price = @v ORDER BY id; END";
    let kinds = ["1", "1.50", "2.000", "1e0", "'1'", "'x'", "NULL", "TRUE", "CAST('2026-01-01' AS DATE)", "-3"];
    for first in kinds {
        for second in kinds {
            let (mut kept, mut fresh) = (db(true, text), db(false, text));
            for v in [first, second, first] {
                for d in [&mut kept, &mut fresh] {
                    d.execute(&format!("SET @v = {v}")).unwrap_or_else(|e| panic!("{v}: {e}"));
                }
                assert_eq!(call(&mut kept, ""), call(&mut fresh, ""), "@v = {v}, first {first}");
            }
        }
    }
}

/// One statement of a loop: its values change each time round, and so does
/// what the table is when the loop changes it.
#[test]
fn a_statement_in_a_loop_follows_its_variables() {
    let text = "CREATE PROCEDURE p(a INT) BEGIN DECLARE i INT DEFAULT 0; WHILE i < a DO UPDATE t SET n = COALESCE(n, 0) + i WHERE id = i; IF i = 3 THEN SET i = i + 1; END IF; DELETE FROM u WHERE t_id = i AND v > i; SET i = i + 1; END WHILE; SELECT id, n FROM t ORDER BY id; END";
    let (mut kept, mut fresh) = (db(true, text), db(false, text));
    for a in ["6", "2", "0", "NULL", "5"] {
        assert_eq!(call(&mut kept, a), call(&mut fresh, a), "p({a})");
    }
    assert_eq!(kept.kept_plans().1, 0);
}

/// A changed table, and a procedure dropped and made again: what was kept
/// for the old one isn't used.
#[test]
fn plans_go_when_the_table_or_the_procedure_changes() {
    let text = "CREATE PROCEDURE p(a INT) BEGIN SELECT * FROM t WHERE grp = a ORDER BY id; END";
    let (mut kept, mut fresh) = (db(true, text), db(false, text));
    let mut both = |sql: &str| {
        for d in [&mut kept, &mut fresh] {
            if !sql.is_empty() {
                d.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }
        for a in ["1", "2", "1"] {
            assert_eq!(call(&mut kept, a), call(&mut fresh, a), "p({a}) after {sql}");
        }
    };
    both("");
    both("ALTER TABLE t ADD COLUMN extra INT DEFAULT 7");
    both("DROP INDEX t_grp ON t");
    both("ALTER TABLE t DROP COLUMN name");
    both("DROP PROCEDURE p");
    both("CREATE PROCEDURE p(a INT) BEGIN SELECT id FROM t WHERE id = a; END");
}
