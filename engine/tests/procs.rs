//! Stored procedures: CREATE PROCEDURE, CALL, and the statements a body holds.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Mem};
use beenga_engine::*;

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn no(d: &mut Db, s: &str) -> String {
    match d.execute_all(s) {
        Ok(o) => panic!("{s}: should be refused, got {o:?}"),
        Err(e) => e.to_string(),
    }
}

fn lines(o: &Output) -> Vec<String> {
    o.rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn rows(d: &mut Db, s: &str) -> Vec<String> {
    lines(&ok(d, s))
}

/// Every result a CALL gives: each SELECT's rows, then "done n".
fn call(d: &mut Db, name: &str, args: &str) -> Vec<Vec<String>> {
    let stmt = sql::parse(&format!("CALL {name}({args})")).unwrap().remove(0);
    let sql::Stmt::Call { name, args } = stmt else { panic!() };
    d.call_as(0, &name, &args)
        .unwrap_or_else(|e| panic!("CALL {name}: {e}"))
        .iter()
        .map(|o| match o {
            Output::Done { affected, .. } => vec![format!("done {affected}")],
            rows => lines(rows),
        })
        .collect()
}

const TABLES: &str = "
    CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20), points INT DEFAULT 0, status INT DEFAULT 1);
    CREATE TABLE activity (id INT AUTO_INCREMENT PRIMARY KEY, userid INT, what VARCHAR(40), n INT);
    INSERT INTO users (name, points) VALUES ('ann', 10), ('bo', 20), ('cy', 30);
";

#[test]
fn a_body_runs_its_statements_in_order() {
    let mut d = db();
    ok(&mut d, TABLES);
    // As mysqldump writes one: a definer, the name in double quotes, a comment, the body in BEGIN and END.
    ok(
        &mut d,
        r#"CREATE DEFINER="appuser"@"%" PROCEDURE "addPoints"(IN uid INT, IN extra INT, why varchar(40) CHARSET utf8mb4)
        COMMENT 'adds points'
        BEGIN
            -- a comment; with a semicolon
            declare total, seen int;
            DECLARE note VARCHAR(40) DEFAULT 'none';
            select points into total from users where id = uid;
            IF total IS NULL THEN
                select 'no such user' as result;
            ELSEIF (extra > 100) THEN
                SELECT 'too many' AS result, extra AS asked;
            ELSE
                set total = total + extra, note = CONCAT(why, '!');
                update users u set u.points = total where u.id = uid;
                insert into activity (userid, what, n) values (uid, note, extra);
                select LAST_INSERT_ID() into seen;
                select 'ok' as result, total as points, seen as act;
                select name, points from users where points >= total order by id;
            END IF;
        END"#,
    );
    assert_eq!(call(&mut d, "addpoints", "1, 5, 'gift'"), [vec!["ok|15|1".to_string()], vec!["ann|15".into(), "bo|20".into(), "cy|30".into()], vec!["done 1".into()]]);
    assert_eq!(rows(&mut d, "SELECT userid, what, n FROM activity"), ["1|gift!|5"]);
    assert_eq!(call(&mut d, "addPoints", "9, 5, 'gift'"), [vec!["no such user".to_string()], vec!["done 0".into()]]);
    assert_eq!(call(&mut d, "addPoints", "2, 500, 'gift'"), [vec!["too many|500".to_string()], vec!["done 0".into()]]);
    assert_eq!(rows(&mut d, "SELECT points FROM users ORDER BY id"), ["15", "20", "30"]);
    // Text that reads as a number goes into a number, as the app sends it.
    assert_eq!(call(&mut d, "addPoints", "'2', '7', 5")[0], ["ok|27|2"]);
    assert_eq!(rows(&mut d, "SELECT what FROM activity WHERE id = 2"), ["5!"]);
    // CALL as a statement gives the last rows.
    assert_eq!(rows(&mut d, "CALL addPoints(3, 1, 'x')"), ["cy|31"]);
}

#[test]
fn variables_out_parameters_and_calls_of_other_procedures() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(
        &mut d,
        "DELIMITER ;;
        CREATE PROCEDURE total_of(IN uid INT, OUT total INT, INOUT calls INT)
        BEGIN
            SELECT SUM(points) INTO total FROM users WHERE id >= uid;
            SET calls = calls + 1;
        END ;;
        CREATE PROCEDURE both()
        BEGIN
            DECLARE a INT; DECLARE b INT; DECLARE c INT DEFAULT 0;
            CALL total_of(1, a, c);
            CALL total_of(3, b, c);
            SET @seen := c;
            CASE WHEN a > b THEN SELECT a, b, 'first' AS bigger; ELSE SELECT 'second' AS bigger; END CASE;
            CASE c WHEN 1 THEN SELECT 'one'; WHEN 2 THEN SELECT 'two' AS n; END CASE;
        END ;;
        DELIMITER ;
        SET @n = 10;",
    );
    assert_eq!(call(&mut d, "both", ""), [vec!["60|30|first".to_string()], vec!["two".into()], vec!["done 0".into()]]);
    assert_eq!(rows(&mut d, "SELECT @seen, @n + 1, @never"), ["2|11|NULL"]);
    ok(&mut d, "CALL total_of(2, @t, @n)");
    assert_eq!(rows(&mut d, "SELECT @t, @n"), ["50|11"]);
    assert_eq!(rows(&mut d, "SELECT name FROM users WHERE points * 5 = @t * 2"), ["bo"]);
    assert!(no(&mut d, "CALL total_of(2, 5, @n)").contains("not a variable"));
    assert!(no(&mut d, "CALL total_of(2)").contains("expected 3, got 1"));
    assert!(no(&mut d, "CALL nothing()").contains("does not exist"));
}

#[test]
fn limit_while_transactions_and_what_a_name_means() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(
        &mut d,
        "CREATE PROCEDURE page(pcount INT, startVal INT, status INT)
        BEGIN
            DECLARE i INT DEFAULT 0;
            -- `status` is the parameter wherever it stands as a value; a column where one is named.
            SELECT name FROM users u WHERE u.status = status ORDER BY id LIMIT startVal, pcount;
            SELECT name FROM users ORDER BY id DESC LIMIT pcount OFFSET startVal;
            WHILE i < 3 DO
                INSERT INTO activity (userid, n) VALUES (i, pcount);
                SET i = i + 1;
            END WHILE;
            START TRANSACTION;
            UPDATE users SET status = 2 WHERE id = 1;
            DELETE FROM activity WHERE userid = 0;
            ROLLBACK;
            START TRANSACTION;
            UPDATE users SET points = points + i WHERE id = 3;
            COMMIT;
            TRUNCATE TABLE activity;
        END",
    );
    assert_eq!(call(&mut d, "page", "2, 1, 1"), [vec!["bo".to_string(), "cy".into()], vec!["bo".into(), "ann".into()], vec!["done 1".into()]]);
    assert_eq!(rows(&mut d, "SELECT status, points FROM users ORDER BY id"), ["1|10", "1|20", "1|33"]);
    assert_eq!(rows(&mut d, "SELECT COUNT(*) FROM activity"), ["0"]);
}

#[test]
fn what_stops_a_procedure_and_what_is_refused() {
    let mut d = db();
    ok(&mut d, TABLES);
    for (sql, why) in [
        ("CREATE PROCEDURE p() BEGIN SELECT 1; ", "expected END"),
        ("CREATE PROCEDURE p() BEGIN SELEC 1; END", "selec"),
        ("CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END", "expected IF"),
        ("CREATE PROCEDURE p() BEGIN DECLARE c CURSOR FOR SELECT 1; END", "CURSOR"),
        ("CREATE PROCEDURE p() BEGIN DECLARE CONTINUE HANDLER FOR NOT FOUND SET @a = 1; END", "HANDLER"),
        ("CREATE PROCEDURE p() BEGIN lp: LOOP LEAVE lp; END LOOP; END", ""),
        ("CREATE PROCEDURE p() BEGIN SELECT ?; END", "?"),
        ("CREATE PROCEDURE p(a INT, a INT) BEGIN SELECT 1; END", "two parameters"),
        ("CREATE PROCEDURE p()", "no body"),
        ("CREATE FUNCTION f() RETURNS INT RETURN 1", "FUNCTION"),
        ("CREATE TRIGGER t BEFORE INSERT ON users FOR EACH ROW SET NEW.points = 0", "TRIGGER"),
    ] {
        let e = no(&mut d, sql);
        assert!(e.contains(why), "{sql}: {e}");
    }
    assert_eq!(d.procedures().count(), 0);
    ok(&mut d, "CREATE PROCEDURE p(n INT) BEGIN INSERT INTO activity (userid) VALUES (n); SELECT nope FROM users; INSERT INTO activity (userid) VALUES (n + 1); END");
    assert!(no(&mut d, "CREATE PROCEDURE P(n INT) BEGIN SELECT 1; END").contains("already exists"));
    ok(&mut d, "CREATE PROCEDURE IF NOT EXISTS p() BEGIN SELECT 1; END");
    // It stops at the statement that fails; the ones before it stay done, as in MySQL.
    assert!(no(&mut d, "CALL p(7)").contains("nope"));
    assert_eq!(rows(&mut d, "SELECT userid FROM activity"), ["7"]);
    assert!(no(&mut d, "CALL p('seven')").contains("parameter n"));
    ok(&mut d, "CREATE PROCEDURE many() BEGIN DECLARE x INT; SELECT id INTO x FROM users; END");
    assert!(no(&mut d, "CALL many()").contains("more than one row"));
    ok(&mut d, "CREATE PROCEDURE unset() BEGIN SET y = 1; END");
    assert!(no(&mut d, "CALL unset()").contains("Undeclared variable: y"));
    ok(&mut d, "CREATE PROCEDURE again(n INT) BEGIN CALL again(n + 1); END");
    assert!(no(&mut d, "CALL again(1)").contains("deep"));
    ok(&mut d, "CREATE PROCEDURE none_found() BEGIN DECLARE x INT DEFAULT 5; SELECT id INTO x FROM users WHERE id = 99; SELECT x; END");
    assert_eq!(rows(&mut d, "CALL none_found()"), ["5"]);
    ok(&mut d, "DROP PROCEDURE many; DROP PROCEDURE IF EXISTS many");
    assert!(no(&mut d, "DROP PROCEDURE many").contains("does not exist"));
    assert!(no(&mut d, "CALL many()").contains("does not exist"));
    // In a transaction, creating one is undone with it.
    ok(&mut d, "BEGIN; CREATE PROCEDURE gone() BEGIN SELECT 1; END; DROP PROCEDURE unset; ROLLBACK");
    assert_eq!(d.procedures().map(|p| p.shown.clone()).collect::<Vec<_>>(), ["again", "none_found", "p", "unset"]);
}

#[test]
fn they_come_back_from_the_log_the_pages_and_an_export() {
    let dir = std::env::temp_dir().join(format!("beenga-procs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("db.log");
    let open = || Db::open_paged(Paging::new(dir.join("db.pages")), |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
    let all = |d: &mut Db| (d.procedures().map(|p| (**p).clone()).collect::<Vec<_>>(), rows(d, "CALL getUser(2)"), rows(d, "SHOW PROCEDURE STATUS").len());
    let mut d = open();
    ok(&mut d, TABLES);
    ok(&mut d, "CREATE PROCEDURE `getUser`(IN uid INT)\nBEGIN\n  SELECT name, 'a;b' AS t FROM users WHERE id = uid; -- it's one\nEND; CREATE PROCEDURE old() BEGIN SELECT 1; END; CREATE PROCEDURE two() SELECT 2; DROP PROCEDURE old");
    let was = all(&mut d);
    assert_eq!((was.0.len(), &was.1, was.2), (2, &vec!["bo|a;b".to_string()], 2));
    assert_eq!(rows(&mut d, "CALL two()"), ["2"]);
    drop(d);
    let mut d = open();
    assert_eq!(all(&mut d), was, "from the log");
    ok(&mut d, "CHECKPOINT");
    drop(d);
    let mut d = open();
    assert_eq!(all(&mut d), was, "from the pages");
    assert_eq!(rows(&mut d, "SHOW CREATE PROCEDURE getuser")[0], "getUser||CREATE PROCEDURE `getUser`(IN uid INT)\nBEGIN\n  SELECT name, 'a;b' AS t FROM users WHERE id = uid; -- it's one\nEND|utf8mb4|utf8mb4_0900_ai_ci|utf8mb4_0900_ai_ci");
    let mut out = Vec::new();
    port::export_sql(&mut d, &mut out).unwrap();
    let sql = String::from_utf8(out).unwrap();
    assert!(sql.contains("DELIMITER ;;\nCREATE PROCEDURE `getUser`"), "{sql}");
    let mut e = db();
    ok(&mut e, &sql);
    assert_eq!(all(&mut e), was, "{sql}");
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_variable_assigned_as_a_statement_runs() {
    let mut d = db();
    ok(&mut d, TABLES);
    ok(&mut d, "CREATE TABLE seats (id INT AUTO_INCREMENT PRIMARY KEY, who VARCHAR(9), sid VARCHAR(9))");
    ok(&mut d, "INSERT INTO seats (who, sid) VALUES ('a', '7'), ('b', NULL), ('c', NULL), ('d', '3'), ('e', NULL)");
    // As a real app's procedure numbers the rows that have no number yet.
    ok(
        &mut d,
        "CREATE PROCEDURE number_them()
        BEGIN
            DECLARE maxid BIGINT;
            select max(CAST(sid as SIGNED))+1 into maxid from seats;
            UPDATE seats u JOIN (SELECT @rank := maxid) r SET sid=@rank:=@rank+1 where u.sid is null;
        END",
    );
    assert_eq!(call(&mut d, "number_them", ""), [vec!["done 3".to_string()]]);
    assert_eq!(rows(&mut d, "SELECT who, sid FROM seats ORDER BY id"), ["a|7", "b|9", "c|10", "d|3", "e|11"]);
    assert_eq!(rows(&mut d, "SELECT @rank"), ["11"]);
    // Outside a procedure too: a running count, each row seeing the one before.
    ok(&mut d, "SET @n = 100");
    assert_eq!(rows(&mut d, "SELECT name, @n := @n + points FROM users ORDER BY id"), ["ann|110", "bo|130", "cy|160"]);
    assert_eq!(rows(&mut d, "SELECT @n, @n := 5, @n"), ["160|5|5"]);
    // A statement that fails leaves the variable as it was.
    assert!(no(&mut d, "SELECT @n := nope FROM users").contains("nope"));
    assert_eq!(rows(&mut d, "SELECT @n"), ["5"]);
}

#[test]
fn numbers_meet_text_as_in_mysql() {
    let mut d = db();
    ok(&mut d, TABLES);
    // A number against text that isn't one: the text counts as the number it starts with, 0 if none.
    assert_eq!(rows(&mut d, "SELECT 22 = '5bdb-x', 5 = '5bdb-x', 0 = 'abc', 1.5 = '1.5e0x', -2 < '-1.5 apples', 3 = ' 3', 0 = ''"), ["0|1|1|1|1|1|1"]);
    assert_eq!(rows(&mut d, "SELECT name FROM users WHERE points > 'x' AND id = '2nd'"), ["bo"]);
    // A number into a text column goes as its digits; a bare column name in VALUES is its default.
    ok(&mut d, "CREATE TABLE notes (id INT AUTO_INCREMENT PRIMARY KEY, uid VARCHAR(8), body VARCHAR(8) DEFAULT 'none', n INT)");
    ok(&mut d, "INSERT INTO notes (uid, body, n) VALUES (18, body, n), (2.5, 'x', 1)");
    assert_eq!(rows(&mut d, "SELECT uid, body, n FROM notes ORDER BY id"), ["18|none|NULL", "2.5|x|1"]);
    assert!(no(&mut d, "INSERT INTO notes (uid) VALUES (123456789)").contains("longer"));
    // Text beside a number in IFNULL and COALESCE gives text: a client then reads '0', not 0.
    ok(&mut d, "INSERT INTO notes (uid, n) VALUES (NULL, 4)");
    assert_eq!(ok(&mut d, "SELECT IFNULL(uid, 0), COALESCE(uid, n, 'x'), IFNULL(n, 0), IFNULL(uid, 'none') FROM notes WHERE n = 4").rows()[0], [Value::Text("0".into()), Value::Text("4".into()), Value::Int(4), Value::Text("none".into())]);
    // NOW() is to the second, NOW(3) to the millisecond.
    assert_eq!(rows(&mut d, "SELECT NOW() = NOW(0), CHAR_LENGTH(CONCAT(NOW(), '')), CHAR_LENGTH(CONCAT(NOW(6), '')) IN (19, 26), NOW(3) >= NOW()"), ["1|19|1|1"]);
    assert_eq!(rows(&mut d, "SELECT 'ok', 'two words', UTC_TIMESTAMP() IS NOT NULL").len(), 1);
    match ok(&mut d, "SELECT 'ok', 'two words' AS t, 5") {
        Output::Rows { columns, .. } => assert_eq!(columns.iter().map(|c| c.shown.clone().unwrap_or(c.name.clone())).collect::<Vec<_>>(), ["ok", "t", "5"]),
        o => panic!("{o:?}"),
    }
}
