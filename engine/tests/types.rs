//! Every column type against null, blank, wrong kind, wrong format, out of
//! range and the edges. A refused value must leave the table unchanged.

use beenga_engine::types::*;
use beenga_engine::*;

fn t(s: &str) -> Value {
    Value::Text(s.into())
}
fn dec(v: i128, s: u8) -> Value {
    Value::Dec { v, s }
}

#[test]
fn sha256_matches_published_values() {
    let hex = |b: [u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(hex(beenga_engine::sha256::sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(hex(beenga_engine::sha256::sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(
        hex(beenga_engine::sha256::sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn whole_numbers_every_width_and_edge() {
    let cases: &[(u8, bool, i64, i64)] = &[
        (8, false, -128, 127),
        (16, false, -32768, 32767),
        (32, false, -2147483648, 2147483647),
        (64, false, i64::MIN, i64::MAX),
        (8, true, 0, 255),
        (16, true, 0, 65535),
        (32, true, 0, 4294967295),
        (64, true, 0, i64::MAX),
    ];
    for &(bits, unsigned, lo, hi) in cases {
        let ty = Type::Int { bits, unsigned };
        assert_eq!(fit(&Value::Int(lo), &ty), Ok(Value::Int(lo)), "{ty:?} low edge");
        assert_eq!(fit(&Value::Int(hi), &ty), Ok(Value::Int(hi)), "{ty:?} high edge");
        if lo > i64::MIN {
            assert!(fit(&Value::Int(lo - 1), &ty).is_err(), "{ty:?} below");
        }
        if hi < i64::MAX {
            assert!(fit(&Value::Int(hi + 1), &ty).is_err(), "{ty:?} above");
        }
        assert_eq!(fit(&Value::Null, &ty), Ok(Value::Null));
        for bad in [t(""), t(" "), t(" 1"), t("1 "), t("1x"), t("abc"), t("1e3"), t("--1"), t("."), t("+")] {
            assert!(fit(&bad, &ty).is_err(), "{ty:?} took {bad:?}");
        }
        assert_eq!(fit(&t("12"), &ty), Ok(Value::Int(12)));
        assert_eq!(fit(&dec(1200, 2), &ty), Ok(Value::Int(12)), "12.00 is whole");
        assert!(fit(&dec(1250, 2), &ty).is_err(), "12.50 is not whole");
        assert!(fit(&t("12.5"), &ty).is_err());
        assert!(fit(&Value::Double(1.5), &ty).is_err());
        assert_eq!(fit(&Value::Bool(true), &ty), Ok(Value::Int(1)));
        assert!(fit(&Value::Date(0), &ty).is_err());
    }
    // A value past i64 entirely.
    assert!(fit(&dec(i64::MAX as i128 + 1, 0), &Type::Int { bits: 64, unsigned: false }).is_err());
    assert!(fit(&t("99999999999999999999"), &Type::Int { bits: 64, unsigned: true }).is_err());
}

#[test]
fn decimals_are_exact_or_refused() {
    let ty = Type::Decimal { p: 5, s: 2 };
    assert_eq!(fit(&dec(12345, 2), &ty), Ok(dec(12345, 2)));
    assert_eq!(fit(&Value::Int(999), &ty), Ok(dec(99900, 2)));
    assert_eq!(fit(&dec(15, 1), &ty), Ok(dec(150, 2)));
    assert_eq!(fit(&dec(1500, 3), &ty), Ok(dec(150, 2)), "trailing zeros are not lost digits");
    assert!(fit(&dec(1505, 3), &ty).is_err(), "1.505 would need rounding");
    assert!(fit(&Value::Int(1000), &ty).is_err(), "1000.00 needs 6 digits");
    assert_eq!(fit(&dec(-99999, 2), &ty), Ok(dec(-99999, 2)));
    assert_eq!(fit(&Value::Double(1.5), &ty), Ok(dec(150, 2)), "a double counts as the shortest decimal it prints as");
    assert_eq!(fit(&Value::Double(0.1), &ty), Ok(dec(10, 2)));
    assert!(fit(&Value::Double(1.555), &ty).is_err(), "1.555 still needs rounding");
    assert!(fit(&Value::Double(1.0 / 3.0), &ty).is_err());
    assert!(fit(&Value::Double(1e300), &ty).is_err());
    assert!(fit(&Value::Double(f64::NAN), &ty).is_err());
    assert_eq!(fit(&t("-0.5"), &ty), Ok(dec(-50, 2)));
    assert_eq!(fit(&t(".5"), &ty), Ok(dec(50, 2)));
    assert_eq!(fit(&t("5."), &ty), Ok(dec(500, 2)));
    for bad in [t(""), t(" "), t("1,5"), t("1.2.3"), t("1e2"), t("five"), t("-"), t(".")] {
        assert!(fit(&bad, &ty).is_err(), "took {bad:?}");
    }
    assert_eq!(fit(&Value::Bool(false), &ty), fit(&Value::Int(0), &ty));
    let big = Type::Decimal { p: 38, s: 0 };
    let max38 = 10i128.pow(38) - 1;
    assert_eq!(fit(&dec(max38, 0), &big), Ok(dec(max38, 0)));
    assert!(parse_decimal(&format!("{}", 10i128.pow(38))).is_none(), "39 digits");
}

#[test]
fn text_lengths_count_characters() {
    let ty = Type::Text { max: Some(3) };
    assert_eq!(fit(&t("abc"), &ty), Ok(t("abc")));
    assert_eq!(fit(&t("äöü"), &ty), Ok(t("äöü")), "three characters, six bytes");
    assert!(fit(&t("abcd"), &ty).is_err());
    assert_eq!(fit(&t(""), &ty), Ok(t("")), "empty text is a value");
    assert_eq!(fit(&Value::Int(5), &ty), Ok(t("5")), "a number goes in as its digits, as in MySQL");
    assert!(fit(&Value::Int(12345), &ty).is_err(), "and is held to the length");
    assert!(fit(&Value::Date(0), &ty).is_err());
    assert_eq!(fit(&t(&"x".repeat(100_000)), &Type::Text { max: None }).map(|_| ()), Ok(()));
}

#[test]
fn dates_and_timestamps() {
    assert_eq!(fit(&t("1970-01-01"), &Type::Date), Ok(Value::Date(0)));
    assert_eq!(fit(&t("2024-02-29"), &Type::Date).map(|v| v.to_string()), Ok("2024-02-29".into()));
    assert_eq!(fit(&t("2000-02-29"), &Type::Date).map(|v| v.to_string()), Ok("2000-02-29".into()));
    for bad in ["2023-02-29", "1900-02-29", "2026-13-01", "2026-00-10", "2026-04-31", "0000-01-01", "2026-1-01", "26-01-01", "2026/01/01", "", " ", "2026-01-01x", "today"] {
        assert!(fit(&t(bad), &Type::Date).is_err(), "date took {bad:?}");
    }
    assert_eq!(fit(&t("0001-01-01"), &Type::Date).map(|v| v.to_string()), Ok("0001-01-01".into()));
    assert_eq!(fit(&t("9999-12-31"), &Type::Date).map(|v| v.to_string()), Ok("9999-12-31".into()));
    // Every day from 1600 to 2400 survives the round trip.
    for d in days_from_civil(1600, 1, 1)..days_from_civil(2400, 1, 1) {
        let s = format_date(d as i32);
        assert_eq!(parse_date(&s), Some(d as i32), "{s}");
    }
    let ts = Type::Timestamp;
    assert_eq!(fit(&t("2026-12-16 10:20:30"), &ts).map(|v| v.to_string()), Ok("2026-12-16 10:20:30".into()));
    assert_eq!(fit(&t("2026-12-16T10:20:30.000001"), &ts).map(|v| v.to_string()), Ok("2026-12-16 10:20:30.000001".into()));
    assert_eq!(fit(&t("2026-12-16 10:20:30.5"), &ts).map(|v| v.to_string()), Ok("2026-12-16 10:20:30.500000".into()));
    assert_eq!(fit(&t("2026-12-16"), &ts).map(|v| v.to_string()), Ok("2026-12-16 00:00:00".into()));
    assert_eq!(fit(&t("1969-12-31 23:59:59.999999"), &ts), Ok(Value::Ts(-1)));
    for bad in ["2026-12-16 24:00:00", "2026-12-16 10:60:00", "2026-12-16 10:00:60", "2026-12-16 10:00", "2026-12-16 10:00:00.1234567", "2026-12-16 10:00:00.", "2026-12-16  10:00:00", "2026-12-16 1:00:00", ""] {
        assert!(fit(&t(bad), &ts).is_err(), "timestamp took {bad:?}");
    }
    assert!(fit(&Value::Int(0), &ts).is_err());
    assert_eq!(fit(&Value::Date(1), &ts), Ok(Value::Ts(86_400_000_000)));
    assert!(fit(&Value::Ts(1), &Type::Date).is_err(), "a timestamp with a time isn't a date");
}

#[test]
fn booleans() {
    for (v, b) in [(Value::Bool(true), true), (Value::Int(1), true), (Value::Int(0), false), (t("TRUE"), true), (t("false"), false), (t("1"), true), (t("0"), false)] {
        assert_eq!(fit(&v, &Type::Bool), Ok(Value::Bool(b)), "{v:?}");
    }
    for bad in [Value::Int(2), Value::Int(-1), t("yes"), t(""), t(" "), dec(15, 1), Value::Double(0.5)] {
        assert!(fit(&bad, &Type::Bool).is_err(), "bool took {bad:?}");
    }
}

#[test]
fn doubles_refuse_infinity() {
    assert_eq!(fit(&Value::Int(3), &Type::Double), Ok(Value::Double(3.0)));
    assert_eq!(fit(&dec(25, 1), &Type::Double), Ok(Value::Double(2.5)));
    assert!(fit(&Value::Double(f64::INFINITY), &Type::Double).is_err());
    assert!(fit(&Value::Double(f64::NAN), &Type::Double).is_err());
    assert!(fit(&t("abc"), &Type::Double).is_err());
}

#[test]
fn doubles_read_exponents_from_text() {
    assert_eq!(fit(&t("1e20"), &Type::Double), Ok(Value::Double(1e20)));
    assert_eq!(fit(&t("-1.5e-3"), &Type::Double), Ok(Value::Double(-1.5e-3)));
    assert_eq!(fit(&t("1E+7"), &Type::Double), Ok(Value::Double(1e7)));
    for bad in ["inf", "-inf", "nan", "infinity", "1e400", "e5", "1e", "1.2.3", "1e5x", ""] {
        assert!(fit(&t(bad), &Type::Double).is_err(), "double took {bad:?}");
    }
}

#[test]
fn arithmetic_is_exact_and_refuses_overflow() {
    assert_eq!(arith(Arith::Add, &dec(150, 2), &dec(5, 1)), Ok(dec(200, 2)));
    assert_eq!(arith(Arith::Mul, &dec(150, 2), &Value::Int(3)), Ok(dec(450, 2)));
    assert_eq!(arith(Arith::Div, &Value::Int(1), &Value::Int(3)), Ok(dec(3333, 4)));
    assert_eq!(arith(Arith::Div, &Value::Int(2), &Value::Int(3)), Ok(dec(6667, 4)), "rounds half away from zero");
    assert_eq!(arith(Arith::Div, &Value::Int(-2), &Value::Int(3)), Ok(dec(-6667, 4)));
    assert_eq!(arith(Arith::Div, &Value::Int(2), &Value::Int(-3)), Ok(dec(-6667, 4)));
    assert!(arith(Arith::Div, &Value::Int(1), &Value::Int(0)).is_err());
    assert!(arith(Arith::Rem, &Value::Int(1), &Value::Int(0)).is_err());
    assert!(arith(Arith::Add, &Value::Int(i64::MAX), &Value::Int(1)).is_err());
    assert!(arith(Arith::Mul, &Value::Int(i64::MIN), &Value::Int(-1)).is_err());
    assert_eq!(arith(Arith::Add, &Value::Null, &Value::Int(1)), Ok(Value::Null));
    assert!(arith(Arith::Add, &t("a"), &Value::Int(1)).is_err());
    assert_eq!(arith(Arith::Add, &t("2"), &Value::Int(1)), Ok(Value::Int(3)));
    assert!(arith(Arith::Add, &Value::Bool(true), &Value::Int(1)).is_err());
    assert!(arith(Arith::Add, &Value::Date(1), &Value::Int(1)).is_err(), "date arithmetic comes later");
    // 0.1 + 0.2 is exactly 0.3 with decimals.
    assert_eq!(arith(Arith::Add, &dec(1, 1), &dec(2, 1)), Ok(dec(3, 1)));
    assert_eq!(round(&dec(12345, 3), 2), Ok(dec(1235, 2)));
    assert_eq!(round(&dec(-12345, 3), 2), Ok(dec(-1235, 2)));
    assert_eq!(round(&dec(12344, 3), 2), Ok(dec(1234, 2)));
    assert_eq!(round(&Value::Int(1250), -2), Ok(dec(1300, 0)));
}

#[test]
fn comparisons_refuse_mixed_kinds() {
    use std::cmp::Ordering::*;
    assert_eq!(compare(&Value::Int(2), &dec(150, 2)), Ok(Some(Greater)));
    assert_eq!(compare(&dec(100, 2), &Value::Int(1)), Ok(Some(Equal)));
    assert_eq!(compare(&Value::Null, &Value::Int(1)), Ok(None));
    assert_eq!(compare(&Value::Date(0), &t("1970-01-02")), Ok(Some(Less)));
    assert_eq!(compare(&t("1970-01-01 00:00:00"), &Value::Date(0)), Ok(Some(Equal)));
    assert!(compare(&Value::Date(0), &t("not a date")).is_err());
    assert_eq!(compare(&t("abc"), &Value::Int(1)), Ok(Some(Less)), "text that isn't a number counts as 0, as in MySQL");
    assert_eq!(compare(&Value::Int(12), &t("12abc")), Ok(Some(Equal)), "or as the number it starts with");
    assert_eq!(compare(&t("5"), &Value::Int(10)), Ok(Some(Less)), "text that is a number compares as one");
    assert!(compare(&Value::Bool(true), &t("x")).is_err());
    assert_eq!(compare(&t("B"), &t("a")), Ok(Some(Less)), "text compares by bytes, so case matters");
    assert_eq!(compare(&dec(i128::MAX / 10, 0), &dec(1, 30)), Ok(Some(Greater)));
}

/// Through SQL: a refused value changes nothing and writes nothing.
#[test]
fn refused_inserts_leave_no_trace() {
    let (mut db, _) = Db::open_on(Box::new(Mem::default())).unwrap();
    db.execute("CREATE TABLE k (n TINYINT NOT NULL, d DECIMAL(4,1), s VARCHAR(2), day DATE, b BOOL)").unwrap();
    db.execute("INSERT INTO k (n) VALUES (1)").unwrap();
    let head = db.head();
    let bad = [
        "INSERT INTO k (n) VALUES (128)",
        "INSERT INTO k (n) VALUES (NULL)",
        "INSERT INTO k (d) VALUES (1.25)",
        "INSERT INTO k (n, d) VALUES (1, 1000)",
        "INSERT INTO k (n, s) VALUES (1, 'abc')",
        "INSERT INTO k (n, s) VALUES (1, TRUE)",
        "INSERT INTO k (n, day) VALUES (1, '2026-02-30')",
        "INSERT INTO k (n, b) VALUES (1, 2)",
        "INSERT INTO k (n) VALUES (1), (2), (300)",
        "INSERT INTO k (n, nope) VALUES (1, 1)",
        "INSERT INTO k (n, n) VALUES (1, 1)",
        "INSERT INTO k (n) VALUES (1, 2)",
        "INSERT INTO k (id, n) VALUES (1, 5)",
        "INSERT INTO k (id, n) VALUES (0, 5)",
        "INSERT INTO k (id, n) VALUES (-3, 5)",
        "INSERT INTO k (id, n) VALUES ('x', 5)",
    ];
    for s in bad {
        assert!(db.execute(s).is_err(), "accepted: {s}");
        assert_eq!(db.head(), head, "wrote to the log: {s}");
        assert_eq!(db.execute("SELECT COUNT(*) FROM k").unwrap().rows()[0][0], Value::Int(1), "changed the table: {s}");
    }
}

/// Drivers send the number of `WHERE ok = ?` as floating point, text or whole.
#[test]
fn true_and_false_compare_with_any_number() {
    let mut d = beenga_engine::Db::in_memory();
    for q in ["CREATE TABLE t (ok BOOLEAN, b BOOLEAN, KEY by_ok (ok))", "INSERT INTO t (ok, b) VALUES (true, true), (false, false), (NULL, NULL), (true, true)"] {
        d.execute(q).unwrap();
    }
    use beenga_engine::Value::*;
    for col in ["ok", "b"] {
        for (op, one, zero) in [("=", "1,4", "2"), ("<>", "2", "1,4"), (">=", "1,4", "1,2,4"), ("<", "2", ""), (">", "", "1,4")] {
            for (values, want) in [([Int(1), Double(1.0), Dec { v: 10, s: 1 }, Text("1".into()), Bool(true)], one), ([Int(0), Double(0.0), Dec { v: 0, s: 1 }, Text("0".into()), Bool(false)], zero)] {
                for v in values {
                    for sql in [format!("SELECT id FROM t WHERE {col} {op} ? ORDER BY id"), format!("SELECT id FROM t WHERE {col} {op} ? OR id = 99 ORDER BY id")] {
                        let s = beenga_engine::sql::bind(&beenga_engine::sql::parse_prepared(&sql).unwrap().0, &[v.clone()]).unwrap();
                        let got = d.run_as(1, s, false).unwrap_or_else(|e| panic!("{sql} with {v:?}: {e}"));
                        assert_eq!(got.rows().iter().map(|r| r[0].to_string()).collect::<Vec<_>>().join(","), want, "{sql} with {v:?}");
                    }
                }
            }
        }
    }
    assert_eq!(d.execute("SELECT COUNT(*) FROM t WHERE ok = 0.5").unwrap().rows()[0][0], Int(0));
    assert_eq!(d.execute("SELECT COUNT(*) FROM t WHERE ok > 0.5").unwrap().rows()[0][0], Int(2));
    assert_eq!(d.execute("SELECT COUNT(*) FROM t WHERE ok < 0.5").unwrap().rows()[0][0], Int(1));
}

/// Each type of column takes a value in every form a client may send it in.
#[test]
fn a_column_takes_its_value_in_every_form_a_driver_sends() {
    use Value::*;
    let forms = |n: i64| vec![Int(n), Double(n as f64), Dec { v: n as i128, s: 0 }, Dec { v: n as i128 * 100, s: 2 }, Text(n.to_string())];
    let int = |bits, unsigned| Type::Int { bits, unsigned };
    let mut numbers = vec![(Type::Decimal { p: 9, s: 2 }, Dec { v: 100, s: 2 }, Dec { v: 0, s: 2 }), (Type::Double, Double(1.0), Double(0.0)), (Type::Bool, Bool(true), Bool(false))];
    numbers.extend([8, 16, 32, 64].iter().flat_map(|b| [(int(*b, false), Int(1), Int(0)), (int(*b, true), Int(1), Int(0))]));
    for (ty, one, zero) in &numbers {
        for (n, want) in [(1, one), (0, zero)] {
            for v in forms(n).into_iter().chain([Bool(n == 1)]) {
                assert_eq!(fit(&v, ty).as_ref(), Ok(want), "{v:?} into {ty:?}");
            }
        }
        // And what isn't one is still refused.
        for v in [Text("x".into()), Text(String::new()), Double(f64::NAN), Date(1), Ts(1)] {
            assert!(fit(&v, ty).is_err(), "{v:?} into {ty:?}");
        }
    }
    for v in forms(2).into_iter().chain(forms(-1)).chain([Double(0.5), Dec { v: 5, s: 1 }]) {
        assert!(fit(&v, &Type::Bool).is_err(), "{v:?} into BOOLEAN");
    }
    for v in forms(5).into_iter().take(3) {
        assert_eq!(fit(&v, &Type::Text { max: Some(5) }), Ok(Text("5".into())), "{v:?} into text");
    }
}
