//! Column types and values.
//!
//! The rule throughout: a value is stored exactly as given, or refused. Nothing
//! is cut short, rounded or guessed. Text that spells a number exactly is
//! accepted for a number column, because many drivers send every parameter as
//! text; text with anything else in it is refused.

use crate::json::Json;
use std::cmp::Ordering;
use std::fmt;

/// Most digits a DECIMAL can hold. i128 holds 38 decimal digits.
pub const MAX_PRECISION: u8 = 38;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    /// Whole numbers in 8, 16, 32 or 64 bits.
    Int { bits: u8, unsigned: bool },
    /// Exact decimal with `p` digits in all, `s` of them after the point.
    Decimal { p: u8, s: u8 },
    Double,
    Bool,
    /// Text, with a most number of characters if one was given.
    Text { max: Option<u32> },
    Date,
    /// Date and time to the microsecond, with no time zone.
    Timestamp,
    /// Checked when stored, and kept in one form (see json.rs).
    Json,
    /// One of these texts. Sorts in the order they are listed, as in MySQL.
    Enum(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    /// `v` scaled by 10^s: 12.50 with s = 2 is v = 1250.
    Dec { v: i128, s: u8 },
    Double(f64),
    Bool(bool),
    Text(String),
    /// Days since 1970-01-01.
    Date(i32),
    /// Microseconds since 1970-01-01 00:00:00.
    Ts(i64),
    /// JSON, as text in the form json.rs writes. Made only from there.
    Json(String),
}

impl Type {
    /// Smallest and largest whole number the type holds.
    pub fn int_range(&self) -> Option<(i64, i64)> {
        match *self {
            Type::Int { bits: 64, unsigned: true } => Some((0, i64::MAX)),
            Type::Int { bits: 64, unsigned: false } => Some((i64::MIN, i64::MAX)),
            Type::Int { bits, unsigned: true } => Some((0, (1i64 << bits) - 1)),
            Type::Int { bits, unsigned: false } => Some((-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)),
            _ => None,
        }
    }

    pub fn sql_name(&self) -> String {
        match self {
            Type::Int { bits, unsigned } => {
                let n = match bits {
                    8 => "TINYINT",
                    16 => "SMALLINT",
                    32 => "INT",
                    _ => "BIGINT",
                };
                if *unsigned { format!("{n} UNSIGNED") } else { n.to_string() }
            }
            Type::Decimal { p, s } => format!("DECIMAL({p},{s})"),
            Type::Double => "DOUBLE".into(),
            Type::Bool => "BOOLEAN".into(),
            Type::Text { max: Some(n) } => format!("VARCHAR({n})"),
            Type::Text { max: None } => "TEXT".into(),
            Type::Date => "DATE".into(),
            Type::Timestamp => "TIMESTAMP".into(),
            Type::Json => "JSON".into(),
            Type::Enum(l) => format!("ENUM({})", l.iter().map(|v| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "''"))).collect::<Vec<_>>().join(",")),
        }
    }
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Int(_) => "a whole number",
            Value::Dec { .. } => "a decimal",
            Value::Double(_) => "a floating-point number",
            Value::Bool(_) => "true/false",
            Value::Text(_) => "text",
            Value::Date(_) => "a date",
            Value::Ts(_) => "a timestamp",
            Value::Json(_) => "JSON",
        }
    }
}

// ---- Decimals ---------------------------------------------------------------

pub fn pow10(n: u8) -> Option<i128> {
    10i128.checked_pow(n as u32)
}

fn digits(mut v: i128) -> u8 {
    let mut n = 1;
    while v.abs() >= 10 {
        v /= 10;
        n += 1;
    }
    n
}

/// The same number at a larger scale, or None if it doesn't fit in i128.
pub fn rescale_up(v: i128, from: u8, to: u8) -> Option<i128> {
    debug_assert!(to >= from);
    v.checked_mul(pow10(to - from)?)
}

/// The same number at scale `to`, only if no digit is lost.
pub fn rescale_exact(v: i128, from: u8, to: u8) -> Option<i128> {
    if to >= from {
        rescale_up(v, from, to)
    } else {
        let f = pow10(from - to)?;
        (v % f == 0).then_some(v / f)
    }
}

/// Parse an exact number written in decimal: an optional sign, digits, and an
/// optional point with more digits. No spaces, no exponent, nothing else.
pub fn parse_decimal(s: &str) -> Option<(i128, u8)> {
    let (neg, body) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let (whole, frac) = match body.split_once('.') {
        Some((w, f)) => (w, f),
        None => (body, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return None;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if body.contains('.') && frac.is_empty() && whole.is_empty() {
        return None;
    }
    let scale: u8 = frac.len().try_into().ok().filter(|s| *s <= MAX_PRECISION)?;
    let mut v: i128 = 0;
    for b in whole.bytes().chain(frac.bytes()) {
        v = v.checked_mul(10)?.checked_add((b - b'0') as i128)?;
    }
    if digits(v) > MAX_PRECISION {
        return None;
    }
    Some((if neg { -v } else { v }, scale))
}

pub fn format_decimal(v: i128, s: u8) -> String {
    let neg = v < 0;
    let mut d = v.unsigned_abs().to_string();
    if s > 0 {
        while d.len() <= s as usize {
            d.insert(0, '0');
        }
        d.insert(d.len() - s as usize, '.');
    }
    if neg { format!("-{d}") } else { d }
}

// ---- Dates ------------------------------------------------------------------

/// Days since 1970-01-01 for a date on the proleptic Gregorian calendar.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

fn fixed_digits(s: &str, n: usize) -> Option<u32> {
    (s.len() == n && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok())?
}

/// `YYYY-MM-DD`, years 0001 to 9999.
pub fn parse_date(s: &str) -> Option<i32> {
    let mut p = s.split('-');
    let (y, m, d) = (fixed_digits(p.next()?, 4)?, fixed_digits(p.next()?, 2)?, fixed_digits(p.next()?, 2)?);
    if p.next().is_some() || y == 0 || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y as i64, m) {
        return None;
    }
    Some(days_from_civil(y as i64, m, d) as i32)
}

/// `YYYY-MM-DD HH:MM:SS`, with a space or a `T`, and up to six digits of
/// fraction. A date alone means midnight.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    if s.len() == 10 {
        return Some(parse_date(s)? as i64 * 86_400_000_000);
    }
    if s.len() < 19 || !matches!(s.as_bytes()[10], b' ' | b'T') {
        return None;
    }
    let day = parse_date(&s[..10])? as i64;
    let (hms, frac) = match s[11..].split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (&s[11..], None),
    };
    let mut p = hms.split(':');
    let (h, mi, se) = (fixed_digits(p.next()?, 2)?, fixed_digits(p.next()?, 2)?, fixed_digits(p.next()?, 2)?);
    if p.next().is_some() || h > 23 || mi > 59 || se > 59 {
        return None;
    }
    let micros = match frac {
        None => 0,
        Some(f) if (1..=6).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) => {
            f.parse::<i64>().ok()? * 10i64.pow(6 - f.len() as u32)
        }
        _ => return None,
    };
    Some(((day * 24 + h as i64) * 60 + mi as i64) * 60_000_000 + se as i64 * 1_000_000 + micros)
}

pub fn format_date(d: i32) -> String {
    let (y, m, dd) = civil_from_days(d as i64);
    format!("{y:04}-{m:02}-{dd:02}")
}

pub fn format_timestamp(t: i64) -> String {
    let day = t.div_euclid(86_400_000_000);
    let rest = t.rem_euclid(86_400_000_000);
    let (h, mi, s, us) = (rest / 3_600_000_000, rest / 60_000_000 % 60, rest / 1_000_000 % 60, rest % 1_000_000);
    let base = format!("{} {h:02}:{mi:02}:{s:02}", format_date(day as i32));
    if us == 0 { base } else { format!("{base}.{us:06}") }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Int(n) => write!(f, "{n}"),
            Value::Dec { v, s } => write!(f, "{}", format_decimal(*v, *s)),
            Value::Double(x) => write!(f, "{x}"),
            Value::Bool(b) => write!(f, "{}", if *b { "1" } else { "0" }),
            Value::Text(s) | Value::Json(s) => write!(f, "{s}"),
            Value::Date(d) => write!(f, "{}", format_date(*d)),
            Value::Ts(t) => write!(f, "{}", format_timestamp(*t)),
        }
    }
}

// ---- Putting a value into a column ------------------------------------------

/// The value as it will be stored in a column of type `ty`, or why it can't be.
/// NULL passes through: whether the column allows it is checked elsewhere.
pub fn fit(v: &Value, ty: &Type) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let refuse = || Err(format!("{} can't go in a {} column", describe(v), ty.sql_name()));
    // A number, string or true/false in JSON goes in as what it is; into a
    // text column JSON goes as its text, as in MySQL.
    if let (Value::Json(s), false) = (v, matches!(ty, Type::Json)) {
        return match ty {
            Type::Text { .. } | Type::Enum(_) => fit(&Value::Text(s.clone()), ty),
            _ => match Json::stored(s)?.scalar() {
                Some(x) => fit(&x, ty),
                None => refuse(),
            },
        };
    }
    // TRUE and FALSE are 1 and 0 to a column of numbers.
    if let (Value::Bool(b), Type::Int { .. } | Type::Decimal { .. } | Type::Double) = (v, ty) {
        return fit(&Value::Int(*b as i64), ty);
    }
    match ty {
        Type::Int { .. } => {
            let (lo, hi) = ty.int_range().unwrap();
            let n: i128 = match v {
                Value::Int(n) => *n as i128,
                Value::Dec { v: raw, s } => match rescale_exact(*raw, *s, 0) {
                    Some(n) => n,
                    None => return Err(format!("{} has a fraction, and a {} column holds whole numbers", describe(v), ty.sql_name())),
                },
                Value::Text(t) => match parse_decimal(t).and_then(|(v, s)| rescale_exact(v, s, 0)) {
                    Some(n) => n,
                    None => return refuse(),
                },
                Value::Double(x) if x.fract() == 0.0 && x.is_finite() && x.abs() < 9.3e18 => *x as i128,
                _ => return refuse(),
            };
            if n < lo as i128 || n > hi as i128 {
                return Err(format!("{n} is out of range for {} ({lo} to {hi})", ty.sql_name()));
            }
            Ok(Value::Int(n as i64))
        }
        Type::Decimal { p, s } => {
            let (raw, from) = match v {
                Value::Int(n) => (*n as i128, 0),
                Value::Dec { v, s } => (*v, *s),
                Value::Text(t) => match parse_decimal(t) {
                    Some(x) => x,
                    None => return refuse(),
                },
                // A floating-point value counts as the shortest decimal that
                // reads back as the same value: 12.5 is 12.5, 0.1 is 0.1. Drivers
                // such as Node's send every number this way.
                Value::Double(x) => match x.is_finite().then(|| parse_decimal(&format!("{x}"))).flatten() {
                    Some(p) => p,
                    None => return Err(format!("{} can't be stored exactly in {}", describe(v), ty.sql_name())),
                },
                _ => return refuse(),
            };
            let Some(scaled) = rescale_exact(raw, from, *s) else {
                return Err(format!("{} has more than {s} digits after the point, and {} keeps {s}: round it first", describe(v), ty.sql_name()));
            };
            if digits(scaled) > *p {
                return Err(format!("{} is too large for {}", describe(v), ty.sql_name()));
            }
            Ok(Value::Dec { v: scaled, s: *s })
        }
        Type::Double => {
            let x = match v {
                Value::Int(n) => *n as f64,
                Value::Dec { v, s } => format_decimal(*v, *s).parse().unwrap(),
                Value::Double(x) => *x,
                Value::Text(t) => match parse_decimal(t) {
                    Some((v, s)) => format_decimal(v, s).parse().unwrap(),
                    // Text such as '1e20' or '-1.5e-3', as CSV files and
                    // dumps write doubles. Only digits, a point, a sign and
                    // an exponent: Rust would also read 'inf' and 'nan'.
                    None if t.bytes().any(|b| b.is_ascii_digit())
                        && t.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')) =>
                    {
                        match t.parse::<f64>() {
                            Ok(x) => x,
                            Err(_) => return refuse(),
                        }
                    }
                    None => return refuse(),
                },
                _ => return refuse(),
            };
            if !x.is_finite() {
                return Err("infinity and NaN can't be stored".into());
            }
            Ok(Value::Double(x))
        }
        Type::Bool => match v {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::Int(0) => Ok(Value::Bool(false)),
            Value::Int(1) => Ok(Value::Bool(true)),
            // As a driver sends a number (Node's: every one is floating point).
            Value::Double(x) if *x == 0.0 || *x == 1.0 => Ok(Value::Bool(*x == 1.0)),
            Value::Dec { v: raw, s } => match rescale_exact(*raw, *s, 0) {
                Some(n @ (0 | 1)) => Ok(Value::Bool(n == 1)),
                _ => refuse(),
            },
            Value::Text(t) => match t.to_ascii_lowercase().as_str() {
                "0" | "false" => Ok(Value::Bool(false)),
                "1" | "true" => Ok(Value::Bool(true)),
                _ => refuse(),
            },
            _ => refuse(),
        },
        // A number goes into text as its digits, as in MySQL.
        Type::Text { .. } if matches!(v, Value::Int(_) | Value::Dec { .. } | Value::Double(_)) => fit(&Value::Text(v.to_string()), ty),
        Type::Text { max } => match v {
            Value::Text(t) => {
                if let Some(m) = max {
                    let n = t.chars().count();
                    if n > *m as usize {
                        return Err(format!("text of {n} characters is longer than {} allows", ty.sql_name()));
                    }
                }
                Ok(Value::Text(t.clone()))
            }
            _ => Err(format!("{} can't go in a {} column: put text in quotes", describe(v), ty.sql_name())),
        },
        Type::Date => match v {
            Value::Date(d) => Ok(Value::Date(*d)),
            Value::Text(t) => parse_date(t).map(Value::Date).ok_or_else(|| format!("{} isn't a date: write YYYY-MM-DD", describe(v))),
            Value::Ts(t) if t.rem_euclid(86_400_000_000) == 0 => Ok(Value::Date(t.div_euclid(86_400_000_000) as i32)),
            _ => refuse(),
        },
        Type::Timestamp => match v {
            Value::Ts(t) => Ok(Value::Ts(*t)),
            Value::Date(d) => Ok(Value::Ts(*d as i64 * 86_400_000_000)),
            Value::Text(t) => {
                parse_timestamp(t).map(Value::Ts).ok_or_else(|| format!("{} isn't a timestamp: write YYYY-MM-DD HH:MM:SS", describe(v)))
            }
            _ => refuse(),
        },
        Type::Enum(l) => match v {
            // As listed; or in other capitals, and then stored as listed.
            Value::Text(t) => match l.iter().find(|x| *x == t).or_else(|| l.iter().find(|x| x.to_lowercase() == t.to_lowercase())) {
                Some(x) => Ok(Value::Text(x.clone())),
                None => Err(format!("{} isn't one of {}", describe(v), ty.sql_name())),
            },
            _ => refuse(),
        },
        Type::Json => match v {
            Value::Json(_) => Ok(v.clone()),
            Value::Text(t) => Json::parse(t).map(|j| j.value_of()).map_err(|e| format!("{} can't go in a JSON column: {e}", describe(v))),
            other => Ok(Json::of(other).value_of()),
        },
    }
}

/// A value as a person would write it, for messages.
pub fn describe(v: &Value) -> String {
    match v {
        Value::Text(t) | Value::Json(t) => {
            let short: String = t.chars().take(40).collect();
            if short.len() < t.len() { format!("'{short}...'") } else { format!("'{t}'") }
        }
        Value::Null => "NULL".into(),
        other => other.to_string(),
    }
}

// ---- Comparing --------------------------------------------------------------

fn num_parts(v: &Value) -> Option<(i128, u8)> {
    match v {
        Value::Int(n) => Some((*n as i128, 0)),
        Value::Dec { v, s } => Some((*v, *s)),
        _ => None,
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(n) => Some(*n as f64),
        Value::Dec { v, s } => format_decimal(*v, *s).parse().ok(),
        Value::Double(x) => Some(*x),
        _ => None,
    }
}

fn cmp_exact(a: (i128, u8), b: (i128, u8)) -> Ordering {
    let s = a.1.max(b.1);
    match (rescale_up(a.0, a.1, s), rescale_up(b.0, b.1, s)) {
        (Some(x), Some(y)) => x.cmp(&y),
        // Too large to line up exactly: the signs and sizes decide.
        _ => {
            let fa = format_decimal(a.0, a.1).parse::<f64>().unwrap();
            let fb = format_decimal(b.0, b.1).parse::<f64>().unwrap();
            fa.partial_cmp(&fb).unwrap()
        }
    }
}

/// Order of two values. NULL compares as unknown (None). Values of kinds that
/// can't be compared are an error, rather than a guess.
/// The number a text starts with ("12abc" is 12), or 0.
pub fn leading_number(t: &str) -> f64 {
    let t = t.trim_start();
    let b = t.as_bytes();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let from = *i;
        while b.get(*i).is_some_and(|c| c.is_ascii_digit()) {
            *i += 1;
        }
        *i > from
    };
    let whole = digits(&mut i);
    let mut end = i;
    if b.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) || whole {
            end = i;
        }
    }
    if !whole && end == 0 {
        return 0.0;
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let mut j = end + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if digits(&mut j) {
            end = j;
        }
    }
    t[..end].parse().unwrap_or(0.0)
}

pub fn compare(a: &Value, b: &Value) -> Result<Option<Ordering>, String> {
    use Value::*;
    if let (Int(x), Int(y)) = (a, b) {
        return Ok(Some(x.cmp(y)));
    }
    if a.is_null() || b.is_null() {
        return Ok(None);
    }
    let ord = match (a, b) {
        (Json(x), Json(y)) if x == y => Ordering::Equal,
        // Against JSON, any value counts as it would inside JSON.
        (Json(_), _) | (_, Json(_)) => crate::json::Json::of(a).order(&crate::json::Json::of(b)),
        (Int(_) | Dec { .. }, Int(_) | Dec { .. }) => cmp_exact(num_parts(a).unwrap(), num_parts(b).unwrap()),
        (Int(_) | Dec { .. } | Double(_), Int(_) | Dec { .. } | Double(_)) => {
            as_f64(a).unwrap().partial_cmp(&as_f64(b).unwrap()).ok_or("NaN can't be compared")?
        }
        (Text(x), Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Bool(x), Bool(y)) => x.cmp(y),
        (Bool(_), Int(_)) | (Int(_), Bool(_)) => {
            let n = |v: &Value| match v {
                Bool(b) => *b as i64,
                Int(n) => *n,
                _ => unreachable!(),
            };
            n(a).cmp(&n(b))
        }
        // Against any number true is 1 and false 0. Drivers send every number
        // of a prepared statement as floating point.
        (Bool(_), Text(t)) if parse_decimal(t).is_none() => return Err(format!("can't compare {} with {}", a.kind(), b.kind())),
        (Bool(x), Dec { .. } | Double(_) | Text(_)) => return compare(&Int(*x as i64), b),
        (Dec { .. } | Double(_) | Text(_), Bool(_)) => return compare(b, a).map(|o| o.map(Ordering::reverse)),
        (Date(x), Date(y)) => x.cmp(y),
        (Ts(x), Ts(y)) => x.cmp(y),
        (Date(x), Ts(y)) => (*x as i64 * 86_400_000_000).cmp(y),
        (Ts(x), Date(y)) => x.cmp(&(*y as i64 * 86_400_000_000)),
        (Date(_) | Ts(_), Text(t)) => {
            let other = fit(&Text(t.clone()), &Type::Timestamp)?;
            return compare(a, &other);
        }
        (Text(_), Date(_) | Ts(_)) => return compare(b, a).map(|o| o.map(Ordering::reverse)),
        (Int(_) | Dec { .. } | Double(_), Text(t)) => match parse_decimal(t) {
            Some((v, s)) => return compare(a, &Dec { v, s }),
            // Text that isn't a number counts as the number it starts with, 0 if none, as in MySQL.
            None => return compare(&Double(as_f64(a).unwrap()), &Double(leading_number(t))),
        },
        (Text(_), Int(_) | Dec { .. } | Double(_)) => return compare(b, a).map(|o| o.map(Ordering::reverse)),
        _ => return Err(format!("can't compare {} with {}", a.kind(), b.kind())),
    };
    Ok(Some(ord))
}

/// Total order for sorting: NULL first, then by `compare`. Kinds that don't
/// compare are ordered by kind, so a sort never fails half-way.
pub fn sort_order(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => match compare(a, b) {
            Ok(Some(o)) => o,
            _ => a.kind().cmp(b.kind()),
        },
    }
}

// ---- Arithmetic -------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// Extra digits after the point that a division of exact numbers keeps. The
/// one place an expression rounds; storing the result in a column that keeps
/// fewer digits is refused rather than rounded again.
pub const DIV_EXTRA_SCALE: u8 = 4;

fn overflow() -> String {
    "the result is too large".into()
}

pub fn arith(op: Arith, a: &Value, b: &Value) -> Result<Value, String> {
    use Value::*;
    if a.is_null() || b.is_null() {
        return Ok(Null);
    }
    let a = &numeric_text(a)?;
    let b = &numeric_text(b)?;
    match (a, b) {
        (Int(x), Int(y)) => {
            let r = match op {
                Arith::Add => x.checked_add(*y),
                Arith::Sub => x.checked_sub(*y),
                Arith::Mul => x.checked_mul(*y),
                Arith::Rem => {
                    if *y == 0 {
                        return Err("division by zero".into());
                    }
                    x.checked_rem(*y)
                }
                Arith::Div => return arith(op, &Dec { v: *x as i128, s: 0 }, &Dec { v: *y as i128, s: 0 }),
            };
            r.map(Int).ok_or_else(overflow)
        }
        (Int(_) | Dec { .. }, Int(_) | Dec { .. }) => {
            let (x, sx) = num_parts(a).unwrap();
            let (y, sy) = num_parts(b).unwrap();
            let (v, s) = match op {
                Arith::Add | Arith::Sub | Arith::Rem => {
                    let s = sx.max(sy);
                    let (x, y) = (rescale_up(x, sx, s).ok_or_else(overflow)?, rescale_up(y, sy, s).ok_or_else(overflow)?);
                    let v = match op {
                        Arith::Add => x.checked_add(y),
                        Arith::Sub => x.checked_sub(y),
                        _ => {
                            if y == 0 {
                                return Err("division by zero".into());
                            }
                            x.checked_rem(y)
                        }
                    };
                    (v.ok_or_else(overflow)?, s)
                }
                Arith::Mul => {
                    let s = sx.checked_add(sy).filter(|s| *s <= MAX_PRECISION).ok_or_else(overflow)?;
                    (x.checked_mul(y).ok_or_else(overflow)?, s)
                }
                Arith::Div => {
                    if y == 0 {
                        return Err("division by zero".into());
                    }
                    // x/10^sx / (y/10^sy), kept to s = sx + extra digits:
                    // v = x * 10^(s + sy - sx) / y, rounded half away from zero.
                    let s = (sx + DIV_EXTRA_SCALE).min(MAX_PRECISION);
                    let num = x.checked_mul(pow10(s + sy - sx).ok_or_else(overflow)?).ok_or_else(overflow)?;
                    let (q, r) = (num / y, num % y);
                    let up = r.unsigned_abs() * 2 >= y.unsigned_abs();
                    let q = if up { q + num.signum() * y.signum() } else { q };
                    (q, s)
                }
            };
            if digits(v) > MAX_PRECISION {
                return Err(overflow());
            }
            Ok(Dec { v, s })
        }
        _ => {
            let (Some(x), Some(y)) = (as_f64(a), as_f64(b)) else {
                return Err(format!("can't do arithmetic on {} and {}", a.kind(), b.kind()));
            };
            let r = match op {
                Arith::Add => x + y,
                Arith::Sub => x - y,
                Arith::Mul => x * y,
                Arith::Div | Arith::Rem if y == 0.0 => return Err("division by zero".into()),
                Arith::Div => x / y,
                Arith::Rem => x % y,
            };
            if r.is_finite() { Ok(Double(r)) } else { Err(overflow()) }
        }
    }
}

/// Text that spells an exact number counts as that number in arithmetic.
fn numeric_text(v: &Value) -> Result<Value, String> {
    match v {
        Value::Text(t) => match parse_decimal(t) {
            Some((v, 0)) if i64::try_from(v).is_ok() => Ok(Value::Int(v as i64)),
            Some((v, s)) => Ok(Value::Dec { v, s }),
            None => Err(format!("can't do arithmetic on {}", describe(v))),
        },
        Value::Int(_) | Value::Dec { .. } | Value::Double(_) => Ok(v.clone()),
        Value::Json(s) => match Json::stored(s)?.scalar() {
            Some(x) => numeric_text(&x),
            None => Err(format!("can't do arithmetic on {}", describe(v))),
        },
        other => Err(format!("can't do arithmetic on {}", other.kind())),
    }
}

/// ROUND(x, n): the one explicit way to drop digits. Half away from zero.
pub fn round(v: &Value, n: i64) -> Result<Value, String> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::Int(_) if n >= 0 => Ok(v.clone()),
        Value::Int(x) => round(&Value::Dec { v: *x as i128, s: 0 }, n),
        Value::Dec { v, s } => {
            let n = n.clamp(-(MAX_PRECISION as i64), MAX_PRECISION as i64);
            if n >= *s as i64 {
                return Ok(Value::Dec { v: *v, s: *s });
            }
            let drop = (*s as i64 - n) as u8;
            let f = pow10(drop).ok_or_else(overflow)?;
            let (q, r) = (v / f, v % f);
            let q = if r.unsigned_abs() * 2 >= f.unsigned_abs() { q + v.signum() } else { q };
            if n >= 0 {
                Ok(Value::Dec { v: q, s: n as u8 })
            } else {
                Ok(Value::Dec { v: q.checked_mul(pow10((-n) as u8).ok_or_else(overflow)?).ok_or_else(overflow)?, s: 0 })
            }
        }
        Value::Double(x) => {
            let f = 10f64.powi(n as i32);
            Ok(Value::Double((x * f).round() / f))
        }
        Value::Text(t) => match parse_decimal(t) {
            Some((v, s)) => round(&Value::Dec { v, s }, n),
            None => Err(format!("can't round {}", describe(v))),
        },
        other => Err(format!("can't round {}", other.kind())),
    }
}

/// A value ordered by `sort_order`, for index keys, groups and sets. Every
/// value in one index column or one group key has the same type, where this
/// order agrees with `compare`.
#[derive(Clone, Debug)]
pub struct OrdVal(pub Value);

impl PartialEq for OrdVal {
    fn eq(&self, o: &Self) -> bool {
        sort_order(&self.0, &o.0) == Ordering::Equal
    }
}
impl Eq for OrdVal {}
impl PartialOrd for OrdVal {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for OrdVal {
    #[inline]
    fn cmp(&self, o: &Self) -> Ordering {
        // Nearly every step down an index compares two of these.
        if let (Value::Int(a), Value::Int(b)) = (&self.0, &o.0) {
            return a.cmp(b);
        }
        sort_order(&self.0, &o.0)
    }
}

/// The values of an index entry, in the order of its columns. One value, which
/// most indexes have, is kept here and not behind a pointer: a search of the
/// index then compares what it has read already. It is ordered,
/// compared and written to the file as the list it stands for.
#[derive(Clone)]
pub enum Entry {
    One(OrdVal),
    Many(Vec<OrdVal>),
}

impl std::ops::Deref for Entry {
    type Target = [OrdVal];
    #[inline]
    fn deref(&self) -> &[OrdVal] {
        match self {
            Entry::One(v) => std::slice::from_ref(v),
            Entry::Many(v) => v,
        }
    }
}

impl From<Vec<OrdVal>> for Entry {
    fn from(mut v: Vec<OrdVal>) -> Entry {
        if v.len() == 1 { Entry::One(v.remove(0)) } else { Entry::Many(v) }
    }
}

impl FromIterator<OrdVal> for Entry {
    fn from_iter<I: IntoIterator<Item = OrdVal>>(from: I) -> Entry {
        let mut from = from.into_iter();
        let Some(first) = from.next() else { return Entry::Many(Vec::new()) };
        match from.next() {
            None => Entry::One(first),
            Some(second) => Entry::Many([first, second].into_iter().chain(from).collect()),
        }
    }
}

impl PartialEq for Entry {
    fn eq(&self, o: &Self) -> bool {
        **self == **o
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Entry {
    #[inline]
    fn cmp(&self, o: &Self) -> Ordering {
        match (self, o) {
            (Entry::One(a), Entry::One(b)) => a.cmp(b),
            _ => (**self).cmp(&**o),
        }
    }
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}
