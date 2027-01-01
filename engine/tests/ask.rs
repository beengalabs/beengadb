//! Questions in plain words: the pieces that need no network.
#![cfg(feature = "server")]

use beenga_engine::server::ask::{http_body, json_str, parse_reply, system_prompt, Anthropic, Auth, Json};
use beenga_engine::Db;

#[test]
fn json_reads_what_the_api_sends() {
    let j = Json::parse(r#" {"a": [1, 2.5, -3e2, true, false, null], "b": {"c": "x\"y\\z\/\n\t\u00e9\ud83d\ude00"}, "e": {}, "f": []} "#).unwrap();
    assert_eq!(j.get("a"), Some(&Json::Arr(vec![Json::Num(1.0), Json::Num(2.5), Json::Num(-300.0), Json::Bool(true), Json::Bool(false), Json::Null])));
    assert_eq!(j.get("b").and_then(|b| b.get("c")).and_then(Json::as_str), Some("x\"y\\z/\n\té😀"));
    assert_eq!(j.get("e"), Some(&Json::Obj(vec![])));
    assert_eq!(j.get("missing"), None);
    // Every string json_str writes reads back the same, control characters and all.
    for s in ["", "plain", "quote \" and \\ backslash", "line\nbreak\r\ttab", "\u{0}\u{1}\u{1f}", "Zoë's 😀 total", "</script>"] {
        assert_eq!(Json::parse(&json_str(s)).unwrap(), Json::Str(s.to_string()), "{s:?}");
    }
    // Broken JSON is refused, never half read.
    for bad in ["", " ", "{", "}", "[1,]", "{\"a\" 1}", "{\"a\":}", "{a:1}", "\"open", "\"bad \\q\"", "\"\\ud83d\"", "\"\\ude00\"", "\"\\u12\"", "01x", "nul", "[1] 2", "\"tab\there\""] {
        assert!(Json::parse(bad).is_err(), "{bad:?} should be refused");
    }
    // Deep nesting is refused, not a crash.
    assert!(Json::parse(&("[".repeat(200) + &"]".repeat(200))).is_err());
    assert!(Json::parse(&("[".repeat(60) + &"]".repeat(60))).is_ok());
}

#[test]
fn replies_give_sql_or_say_why_not() {
    let ok = |t: &str| parse_reply(t).unwrap();
    assert_eq!(ok(r#"{"sql": "SELECT 1", "note": "one"}"#), (Some("SELECT 1".to_string()), "one".to_string()));
    assert_eq!(ok(r#"{"sql": "  SELECT 1 ; ", "note": ""}"#).0.as_deref(), Some("SELECT 1"), "a trailing semicolon and spaces go");
    assert_eq!(ok(r#"{"sql": null, "note": "no such data"}"#), (None, "no such data".to_string()));
    assert_eq!(ok(r#"{"sql": "", "note": "x"}"#).0, None, "blank SQL is no SQL");
    assert_eq!(ok(r#"{"sql": "   ", "note": "x"}"#).0, None);
    assert_eq!(ok(r#"{"sql": "SELECT 2"}"#).1, "", "a missing note is empty");
    for bad in ["", "SELECT 1", "{}", r#"{"sql": 5, "note": "x"}"#, r#"{"sql": ["SELECT 1"]}"#, r#"["SELECT 1"]"#, r#"{"note": "x"}"#, r#"{"sql": "SELECT 1""#] {
        assert!(parse_reply(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn http_answers_plain_and_chunked() {
    let plain = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{\"a\":1}";
    assert_eq!(http_body(plain).unwrap(), (200, "{\"a\":1}".to_string()));
    let chunked = b"HTTP/1.1 400 Bad Request\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;ext=1\r\n:1}\r\n0\r\n\r\n";
    assert_eq!(http_body(chunked).unwrap(), (400, "{\"a\":1}".to_string()));
    for bad in [&b"HTTP/1.1 200 OK\r\n"[..], b"garbage\r\n\r\n", b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\nab\r\n0\r\n\r\n", b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n9\r\nab"] {
        assert!(http_body(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
    }
}

#[test]
fn the_request_is_json_with_the_question_inside() {
    let a = Anthropic::new("claude-haiku-5-5", Auth::Key("k".into()), "low");
    let q = "what's \"Zoë's\" total?\nand\\more";
    let body = Json::parse(&a.body("rules\n\"quoted\"", q)).expect("the body is JSON");
    assert_eq!(body.get("model").and_then(Json::as_str), Some("claude-haiku-5-5"));
    let Some(Json::Arr(m)) = body.get("messages") else { panic!() };
    assert_eq!(m[0].get("content").and_then(Json::as_str), Some(q));
    let Some(Json::Arr(sys)) = body.get("system") else { panic!() };
    assert_eq!(sys[0].get("text").and_then(Json::as_str), Some("rules\n\"quoted\""));
    let oc = body.get("output_config").unwrap();
    assert_eq!(oc.get("effort").and_then(Json::as_str), Some("low"));
    assert_eq!(oc.get("format").and_then(|f| f.get("type")).and_then(Json::as_str), Some("json_schema"));
    assert!(body.get("fallbacks").is_none(), "Haiku has no server-side fallback");
    let o = Anthropic::new("claude-opus-5-5", Auth::Key("k".into()), "low");
    assert_eq!(Json::parse(&o.body("s", "q")).unwrap().get("fallbacks").and_then(Json::as_str), Some("default"));
}

#[test]
fn the_prompt_has_the_tables_allowed_and_no_rows() {
    let mut d = Db::in_memory();
    d.execute_all(
        "CREATE TABLE customer (name TEXT NOT NULL COMMENT 'full name', city TEXT) COMMENT 'people who buy';
         CREATE TABLE orders IN customer (total DECIMAL(10,2), placed DATE, tax DECIMAL(12,3) AS (total * 0.2), INDEX by_placed (placed));
         CREATE TABLE secret (note TEXT);
         INSERT INTO customer (name, city) VALUES ('ROWMARK-ann', 'ROWMARK-oslo');
         INSERT INTO orders (customer_id, total, placed) VALUES (1, 9876.54, '2026-01-02');
         INSERT INTO secret (note) VALUES ('ROWMARK-hidden');",
    )
    .unwrap();
    let all = system_prompt(&mut d, &|_| true);
    for want in ["TABLE customer  -- people who buy", "name TEXT NOT NULL  -- full name", "TABLE orders IN customer", "customer_id BIGINT", "tax DECIMAL(12,3)  -- worked out: total * 0.2", "INDEX by_placed (placed)", "TABLE secret"] {
        assert!(all.contains(want), "missing {want:?} in\n{all}");
    }
    assert!(!all.contains("ROWMARK") && !all.contains("9876"), "no row's value is in the prompt");
    let some = system_prompt(&mut d, &|t| t != "secret");
    assert!(some.contains("TABLE orders") && !some.contains("secret"), "a table the account can't read isn't named");
    assert!(system_prompt(&mut d, &|_| false).contains("may not read any table"));
}

#[test]
fn questions_go_in_the_log_and_outlive_a_rollback() {
    use beenga_engine::db::Question;
    use beenga_engine::log::Medium;
    use beenga_engine::Mem;
    let (mut d, _) = Db::open_on(Box::new(Mem::default())).unwrap();
    d.execute("CREATE TABLE t (n INT)").unwrap();
    d.execute("BEGIN").unwrap();
    d.execute("INSERT INTO t (n) VALUES (1)").unwrap();
    let q = |text: &str| Question { user: "ann".into(), at: 7, question: text.into(), model: "m".into(), sql: "SELECT 1".into(), outcome: "gave 1 row".into() };
    assert_eq!(d.record_question(q("what's in t? 'quoted' é")).unwrap(), 1);
    d.execute("ROLLBACK").unwrap();
    assert_eq!(d.record_question(q("second")).unwrap(), 2);
    let medium: Box<dyn Medium + Send> = d.into_medium().unwrap();
    let (mut d, _) = Db::open_on(medium).unwrap();
    assert_eq!(d.questions().len(), 2);
    assert_eq!(d.questions()[0], q("what's in t? 'quoted' é"));
    assert!(d.execute("SELECT * FROM t").map(|o| format!("{o:?}")).unwrap().contains("rows: []"), "the rolled-back insert stays gone");
    // ASK needs the server: the library says so.
    assert!(d.execute("ASK 'how many?'").is_err());
    assert!(d.execute("ASK ''").is_err(), "an empty question doesn't parse");
    assert!(d.execute("ASK 5").is_err());
}
