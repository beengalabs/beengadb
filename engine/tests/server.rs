//! The server's pieces, without a network: packets, the values a prepared
//! statement sends, rights, placeholders.
#![cfg(feature = "server")]

use beenga_engine::server::accounts::{Access, Rights};
use beenga_engine::server::wire::*;
use beenga_engine::sql::{bind, parse, parse_prepared, strip_locking};
use beenga_engine::{Db, Output, Value};

#[test]
fn packets_split_at_16_mb_and_join_again() {
    for len in [0usize, 1, 250, 251, 0xff_fffe, 0xff_ffff, 0xff_ffff + 1, 2 * 0xff_ffff + 7] {
        let body: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        let mut out = Vec::new();
        let mut seq = 5u8;
        packet(&mut out, &mut seq, &body);
        let pieces = len / 0xff_ffff + 1;
        assert_eq!(seq, 5 + pieces as u8, "{len} bytes: one packet per 16 MB piece, and an empty one after an exact multiple");
        let (first, back) = read_packet(&mut &out[..]).unwrap();
        assert_eq!(first, 5 + pieces as u8 - 1, "the sequence number of the last piece comes back");
        assert!(back == body, "{len} bytes come back the same");
    }
    // Cut short anywhere, a packet is an error, not a short read.
    let mut out = Vec::new();
    packet(&mut out, &mut 0, b"hello");
    for cut in 0..out.len() {
        assert!(read_packet(&mut &out[..cut]).is_err());
    }
}

#[test]
fn length_numbers_round_trip() {
    for n in [0u64, 1, 250, 251, 0xffff, 0x1_0000, 0xff_ffff, 0x100_0000, u64::MAX] {
        let mut b = Vec::new();
        lenenc(&mut b, n);
        assert_eq!(read_lenenc(&b), Some((n, b.len())), "{n}");
        assert_eq!(read_lenenc(&b[..b.len() - 1]), None, "{n} cut short");
    }
    assert_eq!(read_lenenc(&[0xff]), None, "0xff starts no number");
    assert_eq!(read_lenenc(&[]), None);
}

/// The values part of COM_STMT_EXECUTE, built as a driver would.
fn params(values: &[(u8, bool, Option<Vec<u8>>)]) -> Vec<u8> {
    let n = values.len();
    let mut b = vec![0u8; (n + 7) / 8];
    for (i, v) in values.iter().enumerate() {
        if v.2.is_none() {
            b[i / 8] |= 1 << (i % 8);
        }
    }
    b.push(1);
    for (t, unsigned, _) in values {
        b.extend([*t, if *unsigned { 0x80 } else { 0 }]);
    }
    for (_, _, v) in values {
        if let Some(v) = v {
            b.extend(v);
        }
    }
    b
}

#[test]
fn prepared_values_of_every_type() {
    let s = |x: &str| {
        let mut b = Vec::new();
        lenbytes(&mut b, x.as_bytes());
        Some(b)
    };
    let date = |y: u16, m: u8, d: u8| {
        let mut b = vec![4];
        b.extend(y.to_le_bytes());
        b.extend([m, d]);
        Some(b)
    };
    let mut dt = vec![11];
    dt.extend(2026u16.to_le_bytes());
    dt.extend([12, 16, 10, 20, 30]);
    dt.extend(123456u32.to_le_bytes());
    let cases: Vec<(u8, bool, Option<Vec<u8>>, Value)> = vec![
        (T_TINY, false, Some(vec![0xff]), Value::Int(-1)),
        (T_TINY, true, Some(vec![0xff]), Value::Int(255)),
        (T_SHORT, false, Some(0x8000u16.to_le_bytes().to_vec()), Value::Int(-32768)),
        (T_SHORT, true, Some(0xffffu16.to_le_bytes().to_vec()), Value::Int(65535)),
        (T_LONG, false, Some(u32::MAX.to_le_bytes().to_vec()), Value::Int(-1)),
        (T_LONG, true, Some(u32::MAX.to_le_bytes().to_vec()), Value::Int(4294967295)),
        (T_LONGLONG, false, Some(u64::MAX.to_le_bytes().to_vec()), Value::Int(-1)),
        (T_LONGLONG, true, Some(u64::MAX.to_le_bytes().to_vec()), Value::Dec { v: u64::MAX as i128, s: 0 }),
        (T_DOUBLE, false, Some(1.25f64.to_le_bytes().to_vec()), Value::Double(1.25)),
        (T_FLOAT, false, Some(0.5f32.to_le_bytes().to_vec()), Value::Double(0.5)),
        (T_VAR_STRING, false, s("it's ✓"), Value::Text("it's ✓".into())),
        (T_NEWDECIMAL, false, s("12.50"), Value::Text("12.50".into())),
        (T_DATE, false, date(2026, 2, 28), Value::Date(20512)),
        (T_DATETIME, false, Some(dt), Value::Ts(1797416430123456)),
        (T_VAR_STRING, false, None, Value::Null),
        (T_NULL, false, Some(vec![]), Value::Null),
    ];
    let wire: Vec<_> = cases.iter().map(|(t, u, v, _)| (*t, *u, v.clone())).collect();
    let mut types = Vec::new();
    let got = read_params(&params(&wire), cases.len(), &mut types).unwrap();
    for ((t, u, _, want), got) in cases.iter().zip(&got) {
        assert_eq!(got, want, "type {t:#x} unsigned {u}");
    }
    // Sent again without types, the ones from last time are used.
    let mut again = params(&wire);
    let nb = (cases.len() + 7) / 8;
    again[nb] = 0;
    again.drain(nb + 1..nb + 1 + 2 * cases.len());
    assert_eq!(read_params(&again, cases.len(), &mut types).unwrap(), got);
    // Without types now or before, it's refused.
    assert!(read_params(&again, cases.len(), &mut Vec::new()).is_err());
    // Cut short anywhere, it's refused, never read past the end.
    let whole = params(&wire);
    for cut in 0..whole.len() {
        assert!(read_params(&whole[..cut], cases.len(), &mut Vec::new()).is_err(), "cut at {cut}");
    }
    // Bad dates and text that isn't UTF-8.
    assert!(read_params(&params(&[(T_DATE, false, date(2026, 2, 30))]), 1, &mut Vec::new()).is_err());
    assert!(read_params(&params(&[(T_DATE, false, date(0, 0, 0))]), 1, &mut Vec::new()).is_err());
    assert!(read_params(&params(&[(T_VAR_STRING, false, Some(vec![2, 0xff, 0xfe]))]), 1, &mut Vec::new()).is_err());
    assert!(read_params(&params(&[(T_TIME, false, Some(vec![0]))]), 1, &mut Vec::new()).is_err());
}

#[test]
fn rights_text_reads_back_and_bad_text_is_refused() {
    for good in ["all", "read=*", "write=*", "read=a,b;write=b", "write=x", "read=*;write=a"] {
        let r = Rights::parse(good).unwrap();
        assert_eq!(Rights::parse(&r.text()).unwrap(), r, "{good}");
    }
    let r = Rights::parse("read=a,b;write=b").unwrap();
    assert!(r.may(Access::Read, "a") && r.may(Access::Write, "b") && !r.may(Access::Write, "a") && !r.may(Access::Read, "c"));
    assert!(!Rights::parse("read=*").unwrap().may(Access::Write, "a"), "a part left out allows nothing");
    for bad in ["", "all;read=*", "read", "read=", "read=a,,b", "read=a;", "read=*;read=*", "delete=*", "write=a b", "READ=*", "read=a-b"] {
        assert!(Rights::parse(bad).is_err(), "{bad:?} should be refused");
    }
}

#[test]
fn for_update_comes_off_a_select_only() {
    assert_eq!(strip_locking("SELECT * FROM t FOR UPDATE"), ("SELECT * FROM t ", true));
    assert_eq!(strip_locking("select * from t where id = 1 for share;"), ("select * from t where id = 1 ", true));
    assert_eq!(strip_locking("SELECT a FROM t LOCK IN SHARE MODE  "), ("SELECT a FROM t ", true));
    assert_eq!(strip_locking("SELECT * FROM t WHERE a = 'é' For Update ; "), ("SELECT * FROM t WHERE a = 'é' ", true));
    for none in ["", ";", "for update", "é", "ééééé", "SELECTé for shar", "UPDATE t SET a = 1 FOR UPDATE", "SELECT * FROM waitfor update"] {
        assert_eq!(strip_locking(none), (none, false), "{none}");
    }
    assert_eq!(strip_locking("SELECT * FROM t WHERE (a = 1)FOR UPDATE"), ("SELECT * FROM t WHERE (a = 1)", true));
    for same in ["SELECT * FROM t WHERE name = 'for update'", "SELECT * FROM t WHERE x = 1 ORDER BY id", "UPDATE t SET a = 1 FOR UPDATE", "SELECT myfor update"] {
        assert_eq!(strip_locking(same), (same, false), "{same}");
    }
}

#[test]
fn placeholders_take_values_and_only_where_prepared() {
    let mut db = Db::in_memory();
    db.execute("CREATE TABLE t (name VARCHAR(40), n INT)").unwrap();
    let (ins, count) = parse_prepared("INSERT INTO t (name, n) VALUES (?, ?)").unwrap();
    assert_eq!(count, 2);
    for (name, n) in [("a", 1), ("b'); DROP TABLE t; --", 2)] {
        db.run(bind(&ins, &[Value::Text(name.into()), Value::Int(n)]).unwrap()).unwrap();
    }
    assert!(bind(&ins, &[Value::Text("x".into())]).is_err(), "too few values");
    let (sel, count) = parse_prepared("SELECT name FROM t WHERE n > ? AND name <> ? ORDER BY id").unwrap();
    assert_eq!(count, 2);
    let Output::Rows { rows, .. } = db.run(bind(&sel, &[Value::Int(1), Value::Text("zz".into())]).unwrap()).unwrap() else { panic!() };
    assert_eq!(rows, vec![vec![Value::Text("b'); DROP TABLE t; --".into())]]);
    assert!(parse("SELECT ?").is_err(), "? outside a prepared statement");
    assert!(parse_prepared("SELECT 1; SELECT 2").is_err(), "one statement at a time");
    let (upd, count) = parse_prepared("UPDATE t SET n = n + ? WHERE name IN (?, ?) AND n BETWEEN ? AND ?").unwrap();
    assert_eq!(count, 5);
    let vals = [Value::Int(10), Value::Text("a".into()), Value::Text("q".into()), Value::Int(0), Value::Int(5)];
    assert_eq!(db.run(bind(&upd, &vals).unwrap()).unwrap(), Output::Done { affected: 1, last_id: None, matched: 1 });
}

#[test]
fn what_a_statement_touches() {
    let mut db = Db::in_memory();
    db.execute_all("CREATE TABLE a (x INT); CREATE TABLE b IN a (x INT); CREATE TABLE c IN b (x INT); CREATE TABLE d (x INT)").unwrap();
    let t = |sql: &str| db.touches(&parse(sql).unwrap().remove(0));
    assert_eq!(t("SELECT * FROM b").read, vec!["b"]);
    assert_eq!(t("DELETE FROM b").write, vec!["b", "c"], "a delete reaches what it owns");
    assert_eq!(t("DELETE FROM a").write, vec!["a", "b", "c"]);
    assert_eq!(t("UPDATE b SET x = 1").write, vec!["b"], "an update in place touches its own table");
    assert_eq!(t("UPDATE b SET a_id = 2").write, vec!["b", "c"], "a move takes what it owns along");
    assert_eq!(t("INSERT INTO c (b_id, x) VALUES (1, 1)").write, vec!["c"]);
    assert!(t("CREATE TABLE e (x INT)").schema && t("DROP TABLE d").schema);
    assert!(t("SELECT 1").read.is_empty());
}

/// A DATETIME column is said to have digits after the seconds only when one
/// of its values does.
#[test]
fn a_time_with_no_fraction_is_sent_as_one() {
    let col = |ty| beenga_engine::db::OutCol { name: "t".into(), ty, shown: None };
    let (whole, part, day) = (Value::Ts(1_797_416_430_000_000), Value::Ts(1_797_416_430_123_456), Value::Date(1));
    let before = Value::Ts(-1_000_000);
    for (rows, want) in [
        (vec![], (0, 19)),
        (vec![vec![whole.clone()]], (0, 19)),
        (vec![vec![Value::Null], vec![whole.clone()], vec![before]], (0, 19)),
        (vec![vec![whole.clone()], vec![part.clone()]], (6, 26)),
        (vec![vec![Value::Ts(-1)]], (6, 26)),
    ] {
        let s = shape(&[col(Some(beenga_engine::Type::Timestamp))], &rows, true);
        assert_eq!((s.cols[0].2.code, s.cols[0].2.decimals, s.cols[0].2.length), (T_DATETIME, want.0, want.1), "{rows:?}");
    }
    // The type worked out from the values gets the same.
    assert_eq!(shape(&[col(None)], &[vec![whole]], true).cols[0].2.decimals, 0);
    assert_eq!(shape(&[col(None)], &[vec![part]], true).cols[0].2.decimals, 6);
    assert_eq!(shape(&[col(None)], &[vec![day]], true).cols[0].2.code, T_DATE);
}

/// Each row of an answer is its own values and nothing of the row before it,
/// and NULL is told from an empty text: as text and as a prepared SELECT.
#[test]
fn rows_go_out_as_they_are() {
    let mut db = Db::in_memory();
    db.execute("CREATE TABLE t (n INT, c VARCHAR(400))").unwrap();
    let long = "w".repeat(300);
    db.execute(&format!("INSERT INTO t (n, c) VALUES (1, 'ab'), (NULL, ''), (-7, NULL), (NULL, NULL), (40, '{long}'), (5, 'z')")).unwrap();
    let Output::Rows { columns, rows } = db.execute("SELECT n, c FROM t ORDER BY id").unwrap() else { panic!() };
    let want: Vec<(Option<i64>, Option<&str>)> = vec![(Some(1), Some("ab")), (None, Some("")), (Some(-7), None), (None, None), (Some(40), Some(&long)), (Some(5), Some("z"))];
    for binary in [false, true] {
        let (mut out, mut seq) = (Vec::new(), 1u8);
        result_set(&mut out, &mut seq, "t", &columns, &rows, 2, binary, false);
        let (mut left, mut packets) = (&out[..], Vec::new());
        while !left.is_empty() {
            packets.push(read_packet(&mut left).unwrap().1);
        }
        // How many columns, each column, and an end before the rows and after them.
        assert_eq!(packets.len(), 1 + 2 + 1 + want.len() + 1);
        for (p, (n, c)) in packets[4..].iter().zip(&want) {
            let mut b = Vec::new();
            if binary {
                b.extend([0, (n.is_none() as u8) << 2 | (c.is_none() as u8) << 3]);
                n.iter().for_each(|n| b.extend((*n as i32).to_le_bytes()));
                c.iter().for_each(|c| lenbytes(&mut b, c.as_bytes()));
            } else {
                for v in [n.map(|n| n.to_string()), c.map(String::from)] {
                    match v {
                        Some(v) => lenbytes(&mut b, v.as_bytes()),
                        None => b.push(0xfb),
                    }
                }
            }
            assert_eq!(p, &b, "{n:?} {c:?}, binary {binary}");
        }
    }
}

/// Every type a column can be announced as, with every kind of value in it: a
/// client that reads a prepared answer by the type said gets the value there is.
#[test]
fn a_prepared_answer_is_read_right_by_the_type_it_is_said_to_have() {
    use beenga_engine::Type;
    let int = |bits, unsigned| Type::Int { bits, unsigned };
    let mut types: Vec<Option<Type>> = vec![None, Some(Type::Double), Some(Type::Bool), Some(Type::Decimal { p: 10, s: 2 }), Some(Type::Text { max: Some(9) }), Some(Type::Date), Some(Type::Timestamp), Some(Type::Json), Some(Type::Enum(vec!["a".to_string()].into()))];
    types.extend([8, 16, 32, 64].iter().flat_map(|b| [Some(int(*b, false)), Some(int(*b, true))]));
    let mut values = vec![
        Value::Null, Value::Bool(true), Value::Double(-2.75), Value::Double(1e200), Value::Dec { v: 424219, s: 2 }, Value::Dec { v: -5, s: 3 }, Value::Dec { v: 10i128.pow(30) + 1, s: 4 },
        Value::Text("w".into()), Value::Date(20_000), Value::Date(-1), Value::Ts(1_797_416_430_000_000), Value::Ts(1_797_416_430_000_123), Value::Json("[1]".into()),
    ];
    values.extend([0, 1, -1, 127, 128, -128, -129, 255, 256, 32767, 32768, -32769, 65535, 65536, 2147483647, 2147483648, -2147483649, 4294967295, 4294967296, i64::MAX, i64::MIN].map(Value::Int));
    let near = |a: &str, b: &str| a == b || matches!((a.parse::<f64>(), b.parse::<f64>()), (Ok(x), Ok(y)) if x == y);
    let mut read = 0;
    for ty in &types {
        for (a, b) in values.iter().flat_map(|a| values.iter().map(move |b| (a, b))) {
            let columns = [beenga_engine::db::OutCol { name: "a".into(), ty: ty.clone(), shown: None }, beenga_engine::db::OutCol { name: "z".into(), ty: Some(int(32, false)), shown: None }];
            let rows: Vec<Vec<Value>> = [a, b].iter().map(|v| vec![(*v).clone(), Value::Int(77)]).collect();
            let (mut out, mut seq) = (Vec::new(), 1u8);
            result_set(&mut out, &mut seq, "t", &columns, &rows, 2, true, false);
            let (mut left, mut packets) = (&out[..], Vec::new());
            while !left.is_empty() {
                packets.push(read_packet(&mut left).unwrap().1);
            }
            // After six texts with their lengths: 0x0c, letters (2), length (4), type, flags (2).
            let mut at = 0;
            (0..6).for_each(|_| at += 1 + packets[1][at] as usize);
            let (code, unsigned) = (packets[1][at + 7], packets[1][at + 8] & 32 != 0);
            for (p, v) in packets[4..6].iter().zip([a, b]) {
                let null = p[1] & 4 != 0;
                assert_eq!(null, v.is_null());
                let p = &p[2..];
                let whole = |n: usize| (p[..n].iter().rev().fold(0u64, |x, b| x << 8 | *b as u64), n);
                let ((got, used), want) = if null { ((String::new(), 0), String::new()) } else {
                    let signed = |n: usize| { let (x, _) = whole(n); let sh = 64 - 8 * n as u32; (if unsigned { x.to_string() } else { ((x << sh) as i64 >> sh).to_string() }, n) };
                    let got = match code {
                        T_TINY => signed(1),
                        T_SHORT => signed(2),
                        T_LONG => signed(4),
                        T_LONGLONG => signed(8),
                        T_DOUBLE => (f64::from_bits(whole(8).0).to_string(), 8),
                        T_DATE | T_DATETIME => {
                            let n = p[0] as usize;
                            let two = |i: usize| format!("{:02}", p[i]);
                            let mut s = format!("{}-{}-{}", u16::from_le_bytes([p[1], p[2]]), two(3), two(4));
                            if code == T_DATETIME { s += &if n > 4 { format!(" {}:{}:{}", two(5), two(6), two(7)) } else { " 00:00:00".into() } }
                            if n > 7 { s += &format!(".{:06}", u32::from_le_bytes([p[8], p[9], p[10], p[11]])) }
                            (s, n + 1)
                        }
                        _ => (String::from_utf8(p[1..1 + p[0] as usize].to_vec()).unwrap(), 1 + p[0] as usize),
                    };
                    let mut want = text_value(v, &Type::Text { max: None }).unwrap();
                    if code == T_DATETIME && matches!(v, Value::Date(_)) { want += " 00:00:00" }
                    (got, want)
                };
                assert!(near(&got, &want), "said to be {ty:?}, sent as {code:#x}: {v:?} is read as {got}, in {rows:?}");
                assert_eq!(p[used..], 77i32.to_le_bytes(), "the column after it, {ty:?}, {rows:?}");
                read += 1;
            }
        }
    }
    println!("{read} values read back");
}

/// A client that asked for no EOF packets gets the same rows, no packet
/// between the columns and them, and an OK packet that begins as an EOF.
#[test]
fn a_result_without_eof_packets_has_the_same_rows() {
    let mut db = Db::in_memory();
    db.execute_all("CREATE TABLE t (n INT, b BOOLEAN, d DATE); INSERT INTO t (n, b, d) VALUES (1, TRUE, '2026-12-31'), (NULL, NULL, NULL)").unwrap();
    for sql in ["SELECT n, b, d FROM t ORDER BY id", "SELECT n, b, d FROM t WHERE n = 9"] {
        let Output::Rows { columns, rows } = db.execute(sql).unwrap() else { panic!() };
        for binary in [false, true] {
            let got = |no_eof| {
                let (mut out, mut seq) = (Vec::new(), 1u8);
                result_set(&mut out, &mut seq, "t", &columns, &rows, 0x0103, binary, no_eof);
                let (mut left, mut l) = (&out[..], Vec::new());
                while !left.is_empty() {
                    let (n, p) = read_packet(&mut left).unwrap();
                    assert_eq!(n as usize, l.len() + 1, "numbered in order");
                    l.push(p);
                }
                l
            };
            let (mut old, new) = (got(false), got(true));
            assert_eq!(old.remove(4), [0xfe, 0, 0, 3, 1], "the end of the columns");
            assert_eq!(old.pop().unwrap(), [0xfe, 0, 0, 3, 1]);
            assert_eq!(new.last().unwrap(), &[0xfe, 0, 0, 3, 1, 0, 0], "nothing changed, no id, the status, no warnings");
            assert_eq!(old, new[..new.len() - 1]);
            // Said to be bytes: a date, and not a number or a true or false.
            let flags: Vec<bool> = new[1..4].iter().map(|p| p[p.len() - 5] & 128 != 0).collect();
            assert_eq!(flags, [false, false, true]);
        }
    }
}
