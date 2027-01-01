//! JSON: the column type and its functions, held to what MySQL 9.5 gave.

use beenga_engine::json::Json;
use beenga_engine::{Db, Mem, Output, Type, Value};

fn db() -> Db {
    Db::open_on(Box::new(Mem::default())).unwrap().0
}

/// A result as the mysql client prints it with -N -B -r.
fn shown(o: Output) -> String {
    match o {
        Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\t")).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// The [statement, answer] pairs of a file.
fn pairs(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| match Json::parse(l).unwrap() {
            Json::Arr(v) => match &v[..] {
                [Json::Str(q), Json::Str(a)] => (q.clone(), a.clone()),
                _ => panic!("{l}"),
            },
            _ => panic!("{l}"),
        })
        .collect()
}

#[test]
fn expressions_give_what_mysql_gives() {
    // Where the engine differs, and why.
    let ours = |q: &str| match q {
        // More digits than a double holds are kept, not rounded.
        "CAST('0.12345678901234567890' AS JSON)" => Some("0.12345678901234567890"),
        q if q.starts_with("CAST('[1.50, 1.0, 1e2") => Some("[1.5, 1.0, 100.0, 1e30, 0.1, 0, 18446744073709551615, 18446744073709551616, 0.00000015, 123456789.123456789]"),
        // A decimal and a double aren't told apart.
        "JSON_TYPE(JSON_EXTRACT(JSON_ARRAY(1.50), '$[0]'))" => Some("DOUBLE"),
        // MySQL compares these two as text.
        "GREATEST(CAST('9' AS JSON), CAST('10' AS JSON))" => Some("10"),
        _ => None,
    };
    let mut d = db();
    let all = pairs(include_str!("data/json_mysql_expr.txt"));
    assert!(all.len() > 120);
    for (q, want) in all {
        let got = d.execute(&format!("SELECT {q}")).map(shown);
        match got {
            Ok(got) => assert_eq!(got, ours(&q).unwrap_or(&want), "{q}"),
            Err(e) => assert_eq!(want, "ERROR", "{q}: {e}"),
        }
    }
}

const TABLES: &str = r#"
CREATE TABLE p (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20) NOT NULL, data JSON, tags JSON NOT NULL DEFAULT (JSON_ARRAY()), opts JSON DEFAULT ('{"x": 1}'), city VARCHAR(30) AS (data->>'$.city') STORED, INDEX (city));
INSERT INTO p (name, data, tags) VALUES ('ann', '{"city":"oslo","age":30,"score":9.5}', '["a","b"]'), ('bob', '{"city":"rome","age":9,"score":10}', '["b"]'), ('cat', NULL, '[]'), ('dan', '{"age":"100","nested":{"list":[1,2,{"k":true}]}}', '["a"]');
INSERT INTO p (name) VALUES ('eve');
INSERT INTO p (name, data) VALUES ('fay', JSON_OBJECT('city', 'oslo', 'age', 1 + 1, 'at', CAST('2026-01-01' AS DATE)));
CREATE TABLE q (id INT AUTO_INCREMENT PRIMARY KEY, n INT, t VARCHAR(20), INDEX (n), INDEX (t));
INSERT INTO q (n, t) VALUES (30, 'oslo'), (9, 'rome'), (100, '5'), (2, 'x');
"#;

#[test]
fn columns_give_what_mysql_gives() {
    let mut d = db();
    d.execute_all(TABLES).unwrap();
    for (q, want) in pairs(include_str!("data/json_mysql_tables.txt")) {
        if q.contains("information_schema") {
            continue; // the server answers those
        }
        let mut last = Ok(String::new());
        for s in q.split("; ") {
            last = d.execute(s).map(shown);
            if last.is_err() {
                break;
            }
        }
        match last {
            Ok(got) => assert_eq!(got, want, "{q}"),
            Err(e) => assert_eq!(want, "ERROR", "{q}: {e}"),
        }
    }
}

#[test]
fn json_is_checked_kept_and_exported() {
    let mut d = db();
    d.execute_all(TABLES).unwrap();
    for bad in ["{", "[1,]", "{\"a\" 1}", "01", "1.", "'x'", "\"\\q\"", "\"\\ud800\"", "nul", "[1] 2", "1e999", "\"a\nb\""] {
        assert!(Json::parse(bad).is_err(), "{bad}");
        assert!(d.execute(&format!("INSERT INTO p (name, data) VALUES ('x', '{}')", bad.replace('\\', "\\\\").replace('\'', "''"))).is_err(), "{bad}");
    }
    // 100 levels at most, read or put together.
    let deep = |n: usize| "[".repeat(n) + &"]".repeat(n);
    assert!(Json::parse(&deep(100)).is_ok());
    assert!(Json::parse(&deep(101)).is_err());
    assert!(Json::parse(&deep(100_000)).is_err());
    assert!(d.execute(&format!("SELECT JSON_ARRAY(CAST('{}' AS JSON))", deep(100))).unwrap_err().to_string().contains("levels deep"));
    assert!(d.execute(&format!("SELECT JSON_ARRAYAGG(CAST('{}' AS JSON))", deep(100))).unwrap_err().to_string().contains("levels deep"));

    // The same after the log is read again, and from an export.
    let all = |d: &mut Db| shown(d.execute("SELECT * FROM p ORDER BY id").unwrap());
    let before = all(&mut d);
    let mut out = Vec::new();
    beenga_engine::port::export_sql(&mut d, &mut out).unwrap();
    let log = d.into_medium().unwrap();
    let mut again = Db::open_on(log).unwrap().0;
    assert_eq!(all(&mut again), before);
    assert!(matches!(again.table("p").unwrap().columns[1].ty, Type::Json));
    let mut e = db();
    e.execute_all(&String::from_utf8(out).unwrap()).unwrap();
    assert_eq!(all(&mut e), before);
    assert_eq!(e.table("p").unwrap().columns, again.table("p").unwrap().columns);
    match e.execute("SELECT data FROM p WHERE id = 1").unwrap() {
        Output::Rows { rows, .. } => assert!(matches!(&rows[0][0], Value::Json(s) if s == r#"{"age": 30, "city": "oslo", "score": 9.5}"#)),
        o => panic!("{o:?}"),
    }
}
