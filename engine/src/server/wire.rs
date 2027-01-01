//! The MySQL client/server protocol: packets, results in text and binary
//! form, and the values of prepared statements.

use crate::db::OutCol;
use crate::types::{format_decimal, Type, Value};
use std::io::{self, Read};

/// Most bytes one packet may carry before it is split.
pub(super) const MAX_PAYLOAD: usize = 0xff_ffff;

pub fn read_packet(s: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut body = Vec::new();
    let mut seq;
    loop {
        let mut head = [0u8; 4];
        s.read_exact(&mut head)?;
        let len = u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize;
        seq = head[3];
        let start = body.len();
        if start + len > 64 << 20 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a packet larger than 64 MB"));
        }
        body.resize(start + len, 0);
        s.read_exact(&mut body[start..])?;
        if len < MAX_PAYLOAD {
            return Ok((seq, body));
        }
    }
}

pub fn packet(out: &mut Vec<u8>, seq: &mut u8, body: &[u8]) {
    let mut chunks = body.chunks(MAX_PAYLOAD).peekable();
    if body.is_empty() {
        out.extend([0, 0, 0, *seq]);
        *seq = seq.wrapping_add(1);
        return;
    }
    while let Some(c) = chunks.next() {
        out.extend(&(c.len() as u32).to_le_bytes()[..3]);
        out.push(*seq);
        out.extend(c);
        *seq = seq.wrapping_add(1);
        if chunks.peek().is_none() && c.len() == MAX_PAYLOAD {
            out.extend([0, 0, 0, *seq]);
            *seq = seq.wrapping_add(1);
        }
    }
}

pub fn lenenc(out: &mut Vec<u8>, n: u64) {
    match n {
        0..=250 => out.push(n as u8),
        251..=0xffff => {
            out.push(0xfc);
            out.extend(&(n as u16).to_le_bytes());
        }
        0x1_0000..=0xff_ffff => {
            out.push(0xfd);
            out.extend(&(n as u32).to_le_bytes()[..3]);
        }
        _ => {
            out.push(0xfe);
            out.extend(&n.to_le_bytes());
        }
    }
}

pub fn lenbytes(out: &mut Vec<u8>, b: &[u8]) {
    lenenc(out, b.len() as u64);
    out.extend(b);
}

/// Status bits in OK and EOF packets.
pub const IN_TRANS: u16 = 0x0001;
pub const AUTOCOMMIT: u16 = 0x0002;

pub fn ok(affected: u64, last_id: u64, status: u16) -> Vec<u8> {
    let mut b = vec![0u8];
    lenenc(&mut b, affected);
    lenenc(&mut b, last_id);
    b.extend(status.to_le_bytes());
    b.extend([0, 0]);
    b
}

pub fn eof(status: u16) -> Vec<u8> {
    let mut b = vec![0xfe, 0, 0];
    b.extend(status.to_le_bytes());
    b
}

/// What ends the rows of a result, for this client. One that asked for
/// `CLIENT_DEPRECATE_EOF` gets an OK packet with the first byte of an EOF.
pub fn ending(status: u16, no_eof: bool) -> Vec<u8> {
    if !no_eof {
        return eof(status);
    }
    let mut b = ok(0, 0, status);
    b[0] = 0xfe;
    b
}

pub fn err(code: u16, state: &str, message: &str) -> Vec<u8> {
    let mut b = vec![0xff];
    b.extend(code.to_le_bytes());
    b.push(b'#');
    b.extend(state.as_bytes());
    b.extend(message.as_bytes());
    b
}

// ---- Column types -------------------------------------------------------------

pub const T_TINY: u8 = 0x01;
pub const T_SHORT: u8 = 0x02;
pub const T_LONG: u8 = 0x03;
pub const T_FLOAT: u8 = 0x04;
pub const T_DOUBLE: u8 = 0x05;
pub const T_NULL: u8 = 0x06;
pub const T_TIMESTAMP: u8 = 0x07;
pub const T_LONGLONG: u8 = 0x08;
pub const T_INT24: u8 = 0x09;
pub const T_DATE: u8 = 0x0a;
pub const T_TIME: u8 = 0x0b;
pub const T_DATETIME: u8 = 0x0c;
pub const T_YEAR: u8 = 0x0d;
pub const T_JSON: u8 = 0xf5;
pub const T_NEWDECIMAL: u8 = 0xf6;
pub const T_VAR_STRING: u8 = 0xfd;

const NOT_NULL: u16 = 1;
const PRI_KEY: u16 = 2;
const UNSIGNED: u16 = 32;
const BINARY: u16 = 128;

/// How a result column is described to the client.
#[derive(Clone, Debug, PartialEq)]
pub struct ColType {
    pub code: u8,
    pub unsigned: bool,
    pub decimals: u8,
    pub length: u32,
    pub text: bool,
}

pub fn col_type(ty: &Type) -> ColType {
    let n = |code, length| ColType { code, unsigned: false, decimals: 0, length, text: false };
    match ty {
        Type::Int { bits, unsigned } => {
            let (code, len) = match bits {
                8 => (T_TINY, 4),
                16 => (T_SHORT, 6),
                32 => (T_LONG, 11),
                _ => (T_LONGLONG, 20),
            };
            ColType { unsigned: *unsigned, ..n(code, len) }
        }
        Type::Decimal { p, s } => ColType { decimals: *s, ..n(T_NEWDECIMAL, *p as u32 + 2) },
        Type::Double => ColType { decimals: 31, ..n(T_DOUBLE, 22) },
        Type::Bool => n(T_TINY, 1),
        Type::Text { max } => ColType { text: true, ..n(T_VAR_STRING, max.map_or(u32::MAX, |m| m.saturating_mul(4))) },
        Type::Date => n(T_DATE, 10),
        Type::Timestamp => ColType { decimals: 6, ..n(T_DATETIME, 26) },
        Type::Json => n(T_JSON, u32::MAX),
        Type::Enum(l) => ColType { text: true, ..n(T_VAR_STRING, l.iter().map(|v| v.chars().count() as u32 * 4).max().unwrap_or(0)) },
    }
}

/// A type for a column that isn't a plain table column, from its values.
/// Values of more than one kind are sent as text.
pub fn infer(rows: &[Vec<Value>], i: usize) -> Type {
    let mut found: Option<Type> = None;
    for r in rows {
        let t = match &r[i] {
            Value::Null => continue,
            Value::Int(_) => Type::Int { bits: 64, unsigned: false },
            Value::Dec { s, .. } => Type::Decimal { p: 38, s: *s },
            Value::Double(_) => Type::Double,
            Value::Bool(_) => Type::Bool,
            Value::Text(_) => Type::Text { max: None },
            Value::Date(_) => Type::Date,
            Value::Ts(_) => Type::Timestamp,
            Value::Json(_) => Type::Json,
        };
        found = match (found, t) {
            (None, t) => Some(t),
            (Some(Type::Decimal { s: a, .. }), Type::Decimal { s: b, .. }) => Some(Type::Decimal { p: 38, s: a.max(b) }),
            (Some(a), b) if a == b => Some(a),
            _ => return Type::Text { max: None },
        };
    }
    found.unwrap_or(Type::Text { max: None })
}

pub fn column_def(out: &mut Vec<u8>, seq: &mut u8, table: &str, name: &str, ct: &ColType, not_null: bool, primary: bool) {
    let mut b = Vec::new();
    for part in ["def", "beenga", table, table, name, name] {
        lenbytes(&mut b, part.as_bytes());
    }
    b.push(0x0c);
    b.extend(if ct.text { 45u16 } else { 63u16 }.to_le_bytes());
    b.extend(ct.length.to_le_bytes());
    b.push(ct.code);
    let mut flags = 0u16;
    if not_null {
        flags |= NOT_NULL;
    }
    if primary {
        flags |= PRI_KEY;
    }
    if ct.unsigned {
        flags |= UNSIGNED;
    }
    // Not on numbers: Java's driver gives a TINYINT(1) with it as bytes, not
    // as true or false, and MySQL doesn't set it on a table's numbers.
    if !ct.text && matches!(ct.code, T_DATE | T_DATETIME | T_JSON | T_VAR_STRING) {
        flags |= BINARY;
    }
    b.extend(flags.to_le_bytes());
    b.push(ct.decimals);
    b.extend([0, 0]);
    packet(out, seq, &b);
}

/// Text form of a value, as the text protocol sends it.
pub fn text_value(v: &Value, ty: &Type) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "1" } else { "0" }.into()),
        Value::Ts(_) if matches!(ty, Type::Timestamp) => {
            // To the second unless it holds a fraction, as MySQL sends a DATETIME.
            Some(v.to_string())
        }
        Value::Dec { v, s } => Some(format_decimal(*v, *s)),
        other => Some(other.to_string()),
    }
}

/// `text_value` put at the end of `b` with its length, NULL as empty. Text and
/// whole numbers, which most values are, without a string made for them.
fn put_text(b: &mut Vec<u8>, v: &Value, ty: &Type) {
    match v {
        Value::Text(s) | Value::Json(s) => lenbytes(b, s.as_bytes()),
        Value::Int(n) => {
            // The longest is -9223372036854775808.
            let (mut d, mut at, mut left) = ([0u8; 20], 20, n.unsigned_abs());
            loop {
                at -= 1;
                d[at] = b'0' + (left % 10) as u8;
                left /= 10;
                if left == 0 {
                    break;
                }
            }
            if *n < 0 {
                at -= 1;
                d[at] = b'-';
            }
            lenbytes(b, &d[at..]);
        }
        _ => lenbytes(b, text_value(v, ty).unwrap_or_default().as_bytes()),
    }
}

pub struct Shaped {
    pub cols: Vec<(String, Type, ColType, bool)>,
}

/// Whether a prepared statement's row can hold this value as a column of this
/// type is written there: in a fixed number of bytes, or with its length.
fn fits(ct: &ColType, v: &Value) -> bool {
    let bits = match ct.code {
        T_TINY => 8,
        T_SHORT => 16,
        T_LONG => 32,
        T_LONGLONG => 64,
        T_DOUBLE => return matches!(v, Value::Null | Value::Double(_) | Value::Int(_) | Value::Dec { .. } | Value::Bool(_)),
        T_DATE => return matches!(v, Value::Null | Value::Date(_)),
        T_DATETIME => return matches!(v, Value::Null | Value::Ts(_) | Value::Date(_)),
        _ => return true,
    };
    match v {
        Value::Null => true,
        Value::Bool(_) => bits == 8,
        Value::Int(x) if bits == 64 => !ct.unsigned || *x >= 0,
        Value::Int(x) if ct.unsigned => (0..1i64 << bits).contains(x),
        Value::Int(x) => (-(1i64 << (bits - 1))..1i64 << (bits - 1)).contains(x),
        _ => false,
    }
}

/// Work out how each result column is described. `binary`: for a prepared
/// statement, where a client reads a value by the type said here. A type
/// worked out from the query that isn't what a value turned out to be gives
/// way to one that holds them all.
pub fn shape(columns: &[OutCol], rows: &[Vec<Value>], binary: bool) -> Shaped {
    let cols = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let ty = c.ty.clone().unwrap_or_else(|| infer(rows, i));
            let mut ct = col_type(&ty);
            let mut ty = ty;
            if binary && c.ty.is_some() && !rows.iter().all(|r| fits(&ct, &r[i])) {
                ty = infer(rows, i);
                ct = col_type(&ty);
            }
            // Digits after the seconds only if a value has them, as its text
            // shows it. A driver pads a time to the digits said here, so a
            // prepared SELECT would give 10:00:00.000000 where the same
            // SELECT as text gives 10:00:00.
            if matches!(ty, Type::Timestamp) && !rows.iter().any(|r| matches!(r[i], Value::Ts(t) if t % 1_000_000 != 0)) {
                (ct.decimals, ct.length) = (0, 19);
            }
            (c.name.clone(), ty, ct, c.name == "id")
        })
        .collect();
    Shaped { cols }
}

pub fn result_set(out: &mut Vec<u8>, seq: &mut u8, table: &str, columns: &[OutCol], rows: &[Vec<Value>], status: u16, binary: bool, no_eof: bool) {
    let sh = shape(columns, rows, binary);
    let mut b = Vec::new();
    lenenc(&mut b, columns.len() as u64);
    packet(out, seq, &b);
    for (name, _, ct, primary) in &sh.cols {
        column_def(out, seq, table, name, ct, *primary, *primary);
    }
    if !no_eof {
        packet(out, seq, &eof(status));
    }
    for (i, r) in rows.iter().enumerate() {
        b.clear();
        if binary {
            binary_row(&mut b, &sh, r);
        } else {
            for (v, (_, ty, _, _)) in r.iter().zip(&sh.cols) {
                if v.is_null() { b.push(0xfb) } else { put_text(&mut b, v, ty) }
            }
        }
        if i == 0 {
            // The others are most likely about as long.
            out.reserve(((b.len() + b.len() / 8 + 8) * rows.len()).min(1 << 20));
        }
        packet(out, seq, &b);
    }
    packet(out, seq, &ending(status, no_eof));
}

fn binary_row(b: &mut Vec<u8>, sh: &Shaped, r: &[Value]) {
    b.push(0);
    let n = r.len();
    let mut bitmap = vec![0u8; (n + 7 + 2) / 8];
    for (i, v) in r.iter().enumerate() {
        if v.is_null() {
            bitmap[(i + 2) / 8] |= 1 << ((i + 2) % 8);
        }
    }
    b.extend(&bitmap);
    for (v, (_, ty, ct, _)) in r.iter().zip(&sh.cols) {
        if v.is_null() {
            continue;
        }
        match (ct.code, v) {
            (T_TINY, Value::Int(x)) => b.push(*x as u8),
            (T_TINY, Value::Bool(x)) => b.push(*x as u8),
            (T_SHORT, Value::Int(x)) => b.extend((*x as u16).to_le_bytes()),
            (T_LONG, Value::Int(x)) => b.extend((*x as u32).to_le_bytes()),
            (T_LONGLONG, Value::Int(x)) => b.extend((*x as u64).to_le_bytes()),
            (T_DOUBLE, Value::Double(x)) => b.extend(x.to_le_bytes()),
            (T_DOUBLE, Value::Int(x)) => b.extend((*x as f64).to_le_bytes()),
            (T_DOUBLE, Value::Bool(x)) => b.extend(f64::from(*x).to_le_bytes()),
            (T_DOUBLE, Value::Dec { v, s }) => b.extend(format_decimal(*v, *s).parse::<f64>().expect("a decimal reads as a number").to_le_bytes()),
            (T_DATE, Value::Date(d)) => {
                let (y, m, dd) = crate::types::civil_from_days(*d as i64);
                b.push(4);
                b.extend((y as u16).to_le_bytes());
                b.extend([m as u8, dd as u8]);
            }
            (T_DATETIME, Value::Ts(_) | Value::Date(_)) => {
                let t = match v {
                    Value::Ts(t) => *t,
                    Value::Date(d) => *d as i64 * 86_400_000_000,
                    _ => unreachable!(),
                };
                let day = t.div_euclid(86_400_000_000);
                let rest = t.rem_euclid(86_400_000_000);
                let (y, m, d) = crate::types::civil_from_days(day);
                let (h, mi, s, us) = (rest / 3_600_000_000, rest / 60_000_000 % 60, rest / 1_000_000 % 60, rest % 1_000_000);
                b.push(if us == 0 { 7 } else { 11 });
                b.extend((y as u16).to_le_bytes());
                b.extend([m as u8, d as u8, h as u8, mi as u8, s as u8]);
                if us != 0 {
                    b.extend((us as u32).to_le_bytes());
                }
            }
            _ => put_text(b, v, ty),
        }
    }
}

// ---- Values sent with a prepared statement ------------------------------------

/// Read the values of COM_STMT_EXECUTE after the statement id, flags and
/// iteration count. `types` holds the types bound last time, for a client
/// that doesn't send them again.
pub fn read_params(b: &[u8], n: usize, types: &mut Vec<(u8, bool)>) -> Result<Vec<Value>, String> {
    if n == 0 {
        return Ok(Vec::new());
    }
    let bad = || "a prepared statement's values are cut short".to_string();
    let nb = (n + 7) / 8;
    let bitmap = b.get(..nb).ok_or_else(bad)?;
    let mut at = nb;
    let bound = *b.get(at).ok_or_else(bad)?;
    at += 1;
    if bound == 1 {
        types.clear();
        for _ in 0..n {
            let t = b.get(at..at + 2).ok_or_else(bad)?;
            types.push((t[0], t[1] & 0x80 != 0));
            at += 2;
        }
    }
    if types.len() != n {
        return Err("the client never said the types of the values".into());
    }
    let mut out = Vec::with_capacity(n);
    for (i, &(t, unsigned)) in types.iter().enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 || t == T_NULL {
            out.push(Value::Null);
            continue;
        }
        fn take_at<'b>(b: &'b [u8], at: &mut usize, k: usize) -> Result<&'b [u8], String> {
            let s = b.get(*at..*at + k).ok_or("a prepared statement's values are cut short")?;
            *at += k;
            Ok(s)
        }
        let mut take = |k: usize| take_at(b, &mut at, k);
        let v = match t {
            T_TINY => {
                let x = take(1)?[0];
                Value::Int(if unsigned { x as i64 } else { x as i8 as i64 })
            }
            T_SHORT | T_YEAR => {
                let x = u16::from_le_bytes(take(2)?.try_into().unwrap());
                Value::Int(if unsigned { x as i64 } else { x as i16 as i64 })
            }
            T_LONG | T_INT24 => {
                let x = u32::from_le_bytes(take(4)?.try_into().unwrap());
                Value::Int(if unsigned { x as i64 } else { x as i32 as i64 })
            }
            T_LONGLONG => {
                let x = u64::from_le_bytes(take(8)?.try_into().unwrap());
                if unsigned && x > i64::MAX as u64 {
                    Value::Dec { v: x as i128, s: 0 }
                } else {
                    Value::Int(x as i64)
                }
            }
            T_FLOAT => Value::Double(f32::from_le_bytes(take(4)?.try_into().unwrap()) as f64),
            T_DOUBLE => Value::Double(f64::from_le_bytes(take(8)?.try_into().unwrap())),
            T_DATE | T_DATETIME | T_TIMESTAMP => {
                let len = take(1)?[0] as usize;
                let p = take(len)?.to_vec();
                let g = |i: usize| p.get(i).copied().unwrap_or(0) as u32;
                let (y, m, d) = (if len >= 2 { u16::from_le_bytes([p[0], p[1]]) as i64 } else { 0 }, g(2), g(3));
                if len == 0 || y == 0 {
                    return Err("the zero date 0000-00-00 isn't a date".into());
                }
                let us = if len >= 11 { u32::from_le_bytes(p[7..11].try_into().unwrap()) as i64 } else { 0 };
                let text = format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", g(4), g(5), g(6));
                let base = crate::types::parse_timestamp(&text).ok_or_else(|| format!("{text} isn't a timestamp"))?;
                if t == T_DATE && len <= 4 {
                    Value::Date((base / 86_400_000_000) as i32)
                } else {
                    Value::Ts(base + us)
                }
            }
            T_TIME => return Err("TIME values aren't a type this engine has yet".into()),
            _ => {
                // Strings, decimals, blobs and JSON all come as text with a length first.
                drop(take);
                let (len, k) = read_lenenc(b.get(at..).unwrap_or(&[])).ok_or_else(bad)?;
                at += k;
                let s = take_at(b, &mut at, len as usize)?;
                Value::Text(String::from_utf8(s.to_vec()).map_err(|_| "a value sent isn't UTF-8 text".to_string())?)
            }
        };
        out.push(v);
    }
    Ok(out)
}

pub fn read_lenenc(b: &[u8]) -> Option<(u64, usize)> {
    match *b.first()? {
        x @ 0..=250 => Some((x as u64, 1)),
        0xfc => Some((u16::from_le_bytes(b.get(1..3)?.try_into().ok()?) as u64, 3)),
        0xfd => Some((u32::from_le_bytes([*b.get(1)?, *b.get(2)?, *b.get(3)?, 0]) as u64, 4)),
        0xfe => Some((u64::from_le_bytes(b.get(1..9)?.try_into().ok()?), 9)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Put straight into the answer, a value is what its text says.
    #[test]
    fn values_put_in_place_are_their_text() {
        let ints = [0, 7, -7, 10, 250, 251, i64::MAX, i64::MIN, i64::MIN + 1];
        let long = "x".repeat(300);
        let mut all: Vec<Value> = ints.into_iter().map(Value::Int).collect();
        all.extend(["", "a", "é", &long].map(|s| Value::Text(s.into())));
        all.extend([Value::Json("{}".into()), Value::Bool(true), Value::Bool(false), Value::Double(1.5), Value::Double(-0.0), Value::Dec { v: -1250, s: 2 }, Value::Date(20_000), Value::Ts(1_700_000_000_000_001)]);
        for v in &all {
            let (mut a, mut b) = (vec![9], vec![9]);
            put_text(&mut a, v, &Type::Json);
            lenbytes(&mut b, v.to_string().as_bytes());
            assert_eq!(a, b, "{v:?}");
        }
    }
}
