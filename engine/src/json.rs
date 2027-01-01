//! JSON values: read, written, compared, searched and changed as MySQL does.
//!
//! A JSON value is kept as text in one form (`Json`'s Display): MySQL's, with
//! an object's names in order of length and then of bytes, the last of two
//! equal names kept, and `, ` and `: ` between things. One difference: a
//! number with more digits than a double holds keeps them all here, where
//! MySQL rounds it.

use crate::types::{compare, format_timestamp, parse_decimal, Value};
use std::cmp::Ordering;
use std::fmt;

/// How deep arrays and objects can go inside each other, as in MySQL.
const MAX_DEPTH: usize = 100;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// A number, as it's written.
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    /// Names in MySQL's order, each once.
    Obj(Vec<(String, Json)>),
}

fn name_order(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

/// Put a name in an object, over the value it had if any.
fn put(o: &mut Vec<(String, Json)>, k: String, v: Json) {
    match o.binary_search_by(|(n, _)| name_order(n, &k)) {
        Ok(i) => o[i].1 = v,
        Err(i) => o.insert(i, (k, v)),
    }
}

/// Text in JSON's quotes.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A double as MySQL writes it in JSON: always with a point or an exponent.
fn double(x: f64) -> String {
    if x == 0.0 || (1e-15..1e15).contains(&x.abs()) {
        let s = format!("{x}");
        if s.contains('.') { s } else { s + ".0" }
    } else {
        format!("{x:e}")
    }
}

impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Json::Null => f.write_str("null"),
            Json::Bool(b) => write!(f, "{b}"),
            Json::Num(n) => f.write_str(n),
            Json::Str(s) => f.write_str(&quote(s)),
            Json::Arr(l) => {
                f.write_str("[")?;
                for (i, x) in l.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{x}")?;
                }
                f.write_str("]")
            }
            Json::Obj(o) => {
                f.write_str("{")?;
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}: {v}", quote(k))?;
                }
                f.write_str("}")
            }
        }
    }
}

// ---- Reading -------------------------------------------------------------------

struct Reader<'a> {
    s: &'a str,
    at: usize,
    /// Text the engine wrote: its numbers are in their form already.
    ours: bool,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.as_bytes().get(self.at).copied()
    }
    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }
    fn bad<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("this isn't JSON: {what} at position {}", self.at))
    }
    fn hex4(&mut self) -> Result<u32, String> {
        match self.s.as_bytes().get(self.at..self.at + 4) {
            Some(h) if h.iter().all(|b| b.is_ascii_hexdigit()) => {
                let n = u32::from_str_radix(&self.s[self.at..self.at + 4], 16).unwrap();
                self.at += 4;
                Ok(n)
            }
            _ => self.bad("\\u needs four hex digits"),
        }
    }
    fn string(&mut self) -> Result<String, String> {
        self.at += 1; // the opening quote
        let mut out = String::new();
        loop {
            let from = self.at;
            while self.peek().is_some_and(|b| b != b'"' && b != b'\\' && b >= 0x20) {
                self.at += 1;
            }
            out.push_str(&self.s[from..self.at]);
            match self.peek() {
                None => return self.bad("a string is never closed"),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let e = self.peek();
                    self.at += 1;
                    match e {
                        Some(c @ (b'"' | b'\\' | b'/')) => out.push(c as char),
                        Some(b'b') => out.push('\u{8}'),
                        Some(b'f') => out.push('\u{c}'),
                        Some(b'n') => out.push('\n'),
                        Some(b'r') => out.push('\r'),
                        Some(b't') => out.push('\t'),
                        Some(b'u') => {
                            let mut n = self.hex4()?;
                            if (0xd800..0xdc00).contains(&n) {
                                if self.s.as_bytes().get(self.at..self.at + 2) != Some(b"\\u") {
                                    return self.bad("half of a surrogate pair");
                                }
                                self.at += 2;
                                let low = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&low) {
                                    return self.bad("half of a surrogate pair");
                                }
                                n = 0x10000 + ((n - 0xd800) << 10) + (low - 0xdc00);
                            }
                            match char::from_u32(n) {
                                Some(c) => out.push(c),
                                None => return self.bad("half of a surrogate pair"),
                            }
                        }
                        _ => {
                            self.at -= 1;
                            return self.bad("an unknown \\ escape");
                        }
                    }
                }
                Some(_) => return self.bad("a control character inside a string"),
            }
        }
    }
    fn number(&mut self) -> Result<Json, String> {
        let b = self.s.as_bytes();
        let from = self.at;
        let digits = |at: &mut usize| {
            let start = *at;
            while b.get(*at).is_some_and(|c| c.is_ascii_digit()) {
                *at += 1;
            }
            *at - start
        };
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let whole = self.at;
        let n = digits(&mut self.at);
        if n == 0 || (n > 1 && b[whole] == b'0') {
            self.at = from;
            return self.bad("expected a value");
        }
        let mut plain = true;
        if self.peek() == Some(b'.') {
            plain = false;
            self.at += 1;
            if digits(&mut self.at) == 0 {
                return self.bad("a number with nothing after its point");
            }
        }
        let mut exponent = false;
        if matches!(self.peek(), Some(b'e' | b'E')) {
            (plain, exponent) = (false, true);
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if digits(&mut self.at) == 0 {
                return self.bad("a number with nothing after its exponent");
            }
        }
        let t = &self.s[from..self.at];
        if self.ours {
            return Ok(Json::Num(t.into()));
        }
        if plain {
            return Ok(Json::Num(if t == "-0" { "0" } else { t }.into()));
        }
        let x: f64 = t.parse().unwrap();
        if !x.is_finite() {
            return self.bad("a number too big");
        }
        let d = double(x);
        // Digits a double can't hold are kept as written.
        let exact = exponent || match (parse_decimal(t), parse_decimal(&d)) {
            (Some((v, s)), Some((w, z))) => compare(&Value::Dec { v, s }, &Value::Dec { v: w, s: z }) == Ok(Some(Ordering::Equal)),
            _ => false,
        };
        Ok(Json::Num(if exact { d } else { t.into() }))
    }
    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_DEPTH {
            return Err(format!("JSON can't be more than {MAX_DEPTH} levels deep"));
        }
        self.space();
        match self.peek() {
            None => self.bad("it ends too soon"),
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b'[') => {
                self.at += 1;
                let mut l = Vec::new();
                self.space();
                if self.peek() == Some(b']') {
                    self.at += 1;
                    return Ok(Json::Arr(l));
                }
                loop {
                    l.push(self.value(depth + 1)?);
                    self.space();
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(b']') => {
                            self.at += 1;
                            return Ok(Json::Arr(l));
                        }
                        _ => return self.bad("expected , or ]"),
                    }
                }
            }
            Some(b'{') => {
                self.at += 1;
                let mut o = Vec::new();
                self.space();
                if self.peek() == Some(b'}') {
                    self.at += 1;
                    return Ok(Json::Obj(o));
                }
                loop {
                    self.space();
                    if self.peek() != Some(b'"') {
                        return self.bad("expected a name in quotes");
                    }
                    let k = self.string()?;
                    self.space();
                    if self.peek() != Some(b':') {
                        return self.bad("expected :");
                    }
                    self.at += 1;
                    let v = self.value(depth + 1)?;
                    put(&mut o, k, v);
                    self.space();
                    match self.peek() {
                        Some(b',') => self.at += 1,
                        Some(b'}') => {
                            self.at += 1;
                            return Ok(Json::Obj(o));
                        }
                        _ => return self.bad("expected , or }"),
                    }
                }
            }
            _ => {
                for (w, v) in [("null", Json::Null), ("true", Json::Bool(true)), ("false", Json::Bool(false))] {
                    if self.s[self.at..].starts_with(w) {
                        self.at += w.len();
                        return Ok(v);
                    }
                }
                self.number()
            }
        }
    }
    fn whole(mut self) -> Result<Json, String> {
        let v = self.value(1)?;
        self.space();
        if self.at < self.s.len() {
            return self.bad("something after the value");
        }
        Ok(v)
    }
}

impl Json {
    /// JSON someone wrote.
    pub fn parse(s: &str) -> Result<Json, String> {
        Reader { s, at: 0, ours: false }.whole()
    }

    /// The text in a `Value::Json`.
    pub fn stored(s: &str) -> Result<Json, String> {
        Reader { s, at: 0, ours: true }.whole()
    }

    /// An SQL value as MySQL puts it in JSON: numbers as they are, dates and
    /// timestamps as strings (a timestamp always with six digits of
    /// fraction), NULL as null.
    pub fn of(v: &Value) -> Json {
        match v {
            Value::Null => Json::Null,
            Value::Int(n) => Json::Num(n.to_string()),
            Value::Dec { .. } => Json::Num(v.to_string()),
            Value::Double(x) => Json::Num(double(*x)),
            Value::Bool(b) => Json::Bool(*b),
            Value::Text(s) => Json::Str(s.clone()),
            Value::Date(_) => Json::Str(v.to_string()),
            Value::Ts(t) => {
                let s = format_timestamp(*t);
                Json::Str(if s.len() == 19 { format!("{s}.000000") } else { s })
            }
            // Written by the engine, so it reads back.
            Value::Json(s) => Json::stored(s).unwrap_or(Json::Null),
        }
    }

    /// The document an argument holds: JSON, or text that is JSON.
    pub fn doc(v: &Value) -> Result<Json, String> {
        match v {
            Value::Json(s) => Json::stored(s),
            Value::Text(s) => Json::parse(s),
            other => Err(format!("this needs JSON, not {}", other.kind())),
        }
    }

    pub fn value_of(&self) -> Value {
        Value::Json(self.to_string())
    }

    /// The same, for a value just put together from others, which may have
    /// come out too deep to be read back.
    fn made(&self) -> Result<Value, String> {
        made(self.to_string())
    }

    /// The SQL value of a number, a string, or true or false.
    pub fn scalar(&self) -> Option<Value> {
        match self {
            Json::Num(n) => Some(match (n.parse::<i64>(), parse_decimal(n)) {
                (Ok(i), _) => Value::Int(i),
                (_, Some((v, s))) => Value::Dec { v, s },
                _ => Value::Double(n.parse().ok()?),
            }),
            Json::Str(s) => Some(Value::Text(s.clone())),
            Json::Bool(b) => Some(Value::Bool(*b)),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Json::Null => "NULL",
            Json::Bool(_) => "BOOLEAN",
            Json::Num(n) if n.contains(['.', 'e']) => "DOUBLE",
            Json::Num(n) if n.parse::<i64>().is_err() && n.parse::<u64>().is_ok() => "UNSIGNED INTEGER",
            Json::Num(_) => "INTEGER",
            Json::Str(_) => "STRING",
            Json::Arr(_) => "ARRAY",
            Json::Obj(_) => "OBJECT",
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Json::Arr(l) => l.len(),
            Json::Obj(o) => o.len(),
            _ => 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// MySQL's order: null, numbers, strings, objects, arrays, false, true.
    pub fn order(&self, o: &Json) -> Ordering {
        let rank = |j: &Json| match j {
            Json::Null => 0,
            Json::Num(_) => 1,
            Json::Str(_) => 2,
            Json::Obj(_) => 3,
            Json::Arr(_) => 4,
            Json::Bool(_) => 5,
        };
        match (self, o) {
            (Json::Num(a), Json::Num(b)) if a == b => Ordering::Equal,
            (Json::Num(_), Json::Num(_)) => match (self.scalar(), o.scalar()) {
                (Some(a), Some(b)) => compare(&a, &b).ok().flatten().unwrap_or(Ordering::Equal),
                _ => Ordering::Equal,
            },
            (Json::Str(a), Json::Str(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Json::Bool(a), Json::Bool(b)) => a.cmp(b),
            (Json::Arr(a), Json::Arr(b)) => a.iter().zip(b).map(|(x, y)| x.order(y)).find(|o| o.is_ne()).unwrap_or(a.len().cmp(&b.len())),
            (Json::Obj(a), Json::Obj(b)) => a.len().cmp(&b.len()).then_with(|| {
                a.iter().zip(b).map(|((k, x), (l, y))| name_order(k, l).then_with(|| x.order(y))).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
            }),
            _ => rank(self).cmp(&rank(o)),
        }
    }

    fn eq_to(&self, o: &Json) -> bool {
        self.order(o).is_eq()
    }

    /// JSON_CONTAINS: an object holds one with some of its names and values,
    /// an array holds what any of its values holds.
    pub fn contains(&self, c: &Json) -> bool {
        match (self, c) {
            (Json::Obj(t), Json::Obj(c)) => c.iter().all(|(k, v)| t.iter().any(|(n, w)| n == k && w.contains(v))),
            (Json::Arr(_), Json::Arr(c)) => c.iter().all(|v| self.contains_one(v)),
            (Json::Arr(_), c) => self.contains_one(c),
            _ => self.eq_to(c),
        }
    }
    fn contains_one(&self, c: &Json) -> bool {
        let Json::Arr(t) = self else { return false };
        t.iter().any(|x| x.contains(c))
    }

    /// JSON_MERGE_PATCH (RFC 7396): null takes a name out.
    pub fn patch(self, p: Json) -> Json {
        let Json::Obj(p) = p else { return p };
        let mut o = match self {
            Json::Obj(o) => o,
            _ => Vec::new(),
        };
        for (k, v) in p {
            let at = o.iter().position(|(n, _)| *n == k);
            if v == Json::Null {
                if let Some(i) = at {
                    o.remove(i);
                }
            } else {
                let old = at.map_or(Json::Null, |i| std::mem::replace(&mut o[i].1, Json::Null));
                put(&mut o, k, old.patch(v));
            }
        }
        Json::Obj(o)
    }

    /// An object from names and values, a later name over an earlier one.
    pub fn object(pairs: impl IntoIterator<Item = (String, Json)>) -> Json {
        let mut o = Vec::new();
        for (k, v) in pairs {
            put(&mut o, k, v);
        }
        Json::Obj(o)
    }
}

/// JSON text put together from the text of other values.
pub fn made(text: String) -> Result<Value, String> {
    let (mut deep, mut most, mut quoted, mut escaped) = (0usize, 0usize, false, false);
    for b in text.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            _ if quoted => {}
            b'[' | b'{' => {
                deep += 1;
                most = most.max(deep);
            }
            b']' | b'}' => deep -= 1,
            _ => {}
        }
    }
    // The innermost can hold values, one level further down.
    if most >= MAX_DEPTH {
        return Err(format!("JSON can't be more than {MAX_DEPTH} levels deep"));
    }
    Ok(Value::Json(text))
}

// ---- Paths ---------------------------------------------------------------------

/// A place in an array, from its start or its end.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pos {
    n: usize,
    from_end: bool,
}

impl Pos {
    /// The place in an array of `len`, or None when it's before its start.
    fn of(&self, len: usize) -> Option<usize> {
        if self.from_end { len.checked_sub(self.n + 1) } else { Some(self.n) }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Leg {
    Name(String),
    AnyName,
    At(Pos),
    AnyAt,
    Range(Pos, Pos),
    /// `**`: here and everywhere below.
    Deep,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Path(Vec<Leg>);

impl Path {
    pub fn parse(s: &str) -> Result<Path, String> {
        let b = s.as_bytes();
        let mut at = 0;
        let bad = |at: usize| Err(format!("'{s}' isn't a JSON path (at position {}): write one like $.name, $.\"a name\" or $.list[0]", at + 1));
        let space = |at: &mut usize| {
            while b.get(*at).is_some_and(|c| c.is_ascii_whitespace()) {
                *at += 1;
            }
        };
        let pos = |at: &mut usize| -> Option<Pos> {
            let number = |at: &mut usize| -> Option<usize> {
                let from = *at;
                while b.get(*at).is_some_and(|c| c.is_ascii_digit()) {
                    *at += 1;
                }
                s[from..*at].parse::<u32>().ok().map(|n| n as usize)
            };
            space(at);
            let p = if s[*at..].starts_with("last") {
                *at += 4;
                space(at);
                let n = if b.get(*at) == Some(&b'-') {
                    *at += 1;
                    space(at);
                    number(at)?
                } else {
                    0
                };
                Pos { n, from_end: true }
            } else {
                Pos { n: number(at)?, from_end: false }
            };
            space(at);
            Some(p)
        };
        space(&mut at);
        if b.get(at) != Some(&b'$') {
            return bad(at);
        }
        at += 1;
        let mut legs = Vec::new();
        loop {
            space(&mut at);
            match b.get(at) {
                None => break,
                Some(b'.') => {
                    at += 1;
                    space(&mut at);
                    match b.get(at) {
                        Some(b'*') => {
                            at += 1;
                            legs.push(Leg::AnyName);
                        }
                        Some(b'"') => {
                            let mut r = Reader { s, at, ours: false };
                            match r.string() {
                                Ok(k) => legs.push(Leg::Name(k)),
                                Err(_) => return bad(at),
                            }
                            at = r.at;
                        }
                        Some(c) if c.is_ascii_alphabetic() || matches!(c, b'_' | b'$') || *c >= 0x80 => {
                            let from = at;
                            while b.get(at).is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$') || *c >= 0x80) {
                                at += 1;
                            }
                            legs.push(Leg::Name(s[from..at].into()));
                        }
                        _ => return bad(at),
                    }
                }
                Some(b'[') => {
                    at += 1;
                    space(&mut at);
                    if b.get(at) == Some(&b'*') {
                        at += 1;
                        space(&mut at);
                        legs.push(Leg::AnyAt);
                    } else {
                        let Some(lo) = pos(&mut at) else { return bad(at) };
                        if s[at..].starts_with("to") {
                            at += 2;
                            let Some(hi) = pos(&mut at) else { return bad(at) };
                            legs.push(Leg::Range(lo, hi));
                        } else {
                            legs.push(Leg::At(lo));
                        }
                    }
                    if b.get(at) != Some(&b']') {
                        return bad(at);
                    }
                    at += 1;
                }
                Some(b'*') if b.get(at + 1) == Some(&b'*') => {
                    at += 2;
                    legs.push(Leg::Deep);
                }
                _ => return bad(at),
            }
        }
        if legs.last() == Some(&Leg::Deep) {
            return bad(at);
        }
        Ok(Path(legs))
    }

    /// Whether it can find more than one value.
    pub fn many(&self) -> bool {
        self.0.iter().any(|l| !matches!(l, Leg::Name(_) | Leg::At(_)))
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// What it finds, in order, each value once.
    pub fn find<'j>(&self, j: &'j Json) -> Vec<&'j Json> {
        fn go<'j>(j: &'j Json, legs: &[Leg], out: &mut Vec<&'j Json>) {
            let Some((leg, rest)) = legs.split_first() else {
                if !out.iter().any(|x| std::ptr::eq(*x, j)) {
                    out.push(j);
                }
                return;
            };
            match (leg, j) {
                (Leg::Name(k), Json::Obj(o)) => {
                    if let Some((_, v)) = o.iter().find(|(n, _)| n == k) {
                        go(v, rest, out);
                    }
                }
                (Leg::AnyName, Json::Obj(o)) => o.iter().for_each(|(_, v)| go(v, rest, out)),
                (Leg::AnyAt, Json::Arr(l)) => l.iter().for_each(|v| go(v, rest, out)),
                (Leg::At(p), Json::Arr(l)) => {
                    if let Some(v) = p.of(l.len()).and_then(|i| l.get(i)) {
                        go(v, rest, out);
                    }
                }
                // A value that isn't an array counts as an array of itself.
                (Leg::At(p), _) if p.of(1) == Some(0) => go(j, rest, out),
                (Leg::Range(a, b), _) => {
                    let len = if let Json::Arr(l) = j { l.len() } else { 1 };
                    let (lo, Some(hi)) = (a.of(len).unwrap_or(0), b.of(len)) else { return };
                    match j {
                        Json::Arr(l) => l.iter().take(hi.saturating_add(1)).skip(lo).for_each(|v| go(v, rest, out)),
                        _ if lo == 0 => go(j, rest, out),
                        _ => {}
                    }
                }
                (Leg::Deep, _) => {
                    go(j, rest, out);
                    match j {
                        Json::Arr(l) => l.iter().for_each(|v| go(v, legs, out)),
                        Json::Obj(o) => o.iter().for_each(|(_, v)| go(v, legs, out)),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        go(j, &self.0, &mut out);
        out
    }

    /// Put `v` where the path says: over a value there if `replace`, as a new
    /// name or a new last (or first) value if `insert`. Changes nothing when
    /// the path's way there doesn't exist.
    pub fn set(&self, j: &mut Json, v: Json, insert: bool, replace: bool) {
        fn go(j: &mut Json, legs: &[Leg], v: Json, insert: bool, replace: bool) {
            let Some((leg, rest)) = legs.split_first() else {
                if replace {
                    *j = v;
                }
                return;
            };
            match (leg, &mut *j) {
                (Leg::Name(k), Json::Obj(o)) => match o.iter().position(|(n, _)| n == k) {
                    Some(i) => go(&mut o[i].1, rest, v, insert, replace),
                    None if rest.is_empty() && insert => put(o, k.clone(), v),
                    None => {}
                },
                (Leg::At(p), Json::Arr(l)) => match p.of(l.len()) {
                    Some(i) if i < l.len() => go(&mut l[i], rest, v, insert, replace),
                    _ if !rest.is_empty() || !insert => {}
                    Some(_) => l.push(v),
                    None => l.insert(0, v),
                },
                (Leg::At(p), _) => match p.of(1) {
                    Some(0) => go(j, rest, v, insert, replace),
                    _ if !rest.is_empty() || !insert => {}
                    after => {
                        let old = std::mem::replace(j, Json::Null);
                        *j = Json::Arr(if after.is_some() { vec![old, v] } else { vec![v, old] });
                    }
                },
                _ => {}
            }
        }
        go(j, &self.0, v, insert, replace)
    }

    /// Take out the value at the path, if there is one.
    pub fn remove(&self, j: &mut Json) {
        fn go(j: &mut Json, legs: &[Leg]) {
            let Some((leg, rest)) = legs.split_first() else { return };
            match (leg, &mut *j) {
                (Leg::Name(k), Json::Obj(o)) => {
                    if let Some(i) = o.iter().position(|(n, _)| n == k) {
                        if rest.is_empty() {
                            o.remove(i);
                        } else {
                            go(&mut o[i].1, rest);
                        }
                    }
                }
                (Leg::At(p), Json::Arr(l)) => {
                    if let Some(i) = p.of(l.len()).filter(|i| *i < l.len()) {
                        if rest.is_empty() {
                            l.remove(i);
                        } else {
                            go(&mut l[i], rest);
                        }
                    }
                }
                (Leg::At(p), _) if p.of(1) == Some(0) => go(j, rest),
                _ => {}
            }
        }
        go(j, &self.0)
    }
}

// ---- The functions -------------------------------------------------------------

/// A JSON function on values already worked out. What goes into a document
/// comes as `Value::Json` (the query engine sees to that); a document is JSON
/// or text holding it.
pub fn call(f: &str, v: &[Value]) -> Result<Value, String> {
    // These take NULL as a value.
    match f {
        "json_array" => return Json::Arr(v.iter().map(Json::of).collect()).made(),
        "json_object" => {
            if v.len() % 2 == 1 {
                return Err("JSON_OBJECT() takes names and values in pairs".into());
            }
            let mut pairs = Vec::new();
            for p in v.chunks(2) {
                if p[0].is_null() {
                    return Err("a name in a JSON object can't be NULL".into());
                }
                pairs.push((p[0].to_string(), Json::of(&p[1])));
            }
            return Json::object(pairs).made();
        }
        _ => {}
    }
    if v.iter().any(|x| x.is_null()) {
        return Ok(Value::Null);
    }
    let path = |v: &Value| match v {
        Value::Text(s) => Path::parse(s),
        other => Err(format!("a JSON path is text, not {}", other.kind())),
    };
    let one = |v: &Value| {
        let p = path(v)?;
        if p.many() { Err(format!("{}() takes a path to one place, without *, ** or a range", f.to_uppercase())) } else { Ok(p) }
    };
    Ok(match f {
        "json_extract" => {
            let j = Json::doc(&v[0])?;
            let paths = v[1..].iter().map(path).collect::<Result<Vec<_>, _>>()?;
            let found: Vec<&Json> = paths.iter().flat_map(|p| p.find(&j)).collect();
            if found.is_empty() {
                Value::Null
            } else if paths.len() == 1 && !paths[0].many() {
                found[0].value_of()
            } else {
                Json::Arr(found.into_iter().cloned().collect()).value_of()
            }
        }
        "json_unquote" => Value::Text(match &v[0] {
            Value::Json(s) => match Json::stored(s)? {
                Json::Str(t) => t,
                _ => s.clone(),
            },
            Value::Text(s) if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') => match Json::parse(s)? {
                Json::Str(t) => t,
                _ => s.clone(),
            },
            Value::Text(s) => s.clone(),
            other => return Err(format!("JSON_UNQUOTE() needs JSON or text, not {}", other.kind())),
        }),
        "json_quote" => match &v[0] {
            Value::Text(s) => Value::Text(quote(s)),
            other => return Err(format!("JSON_QUOTE() needs text, not {}", other.kind())),
        },
        "json_valid" => Value::Bool(match &v[0] {
            Value::Json(_) => true,
            Value::Text(s) => Json::parse(s).is_ok(),
            _ => false,
        }),
        "json_type" => Value::Text(Json::doc(&v[0])?.type_name().into()),
        "json_length" | "json_keys" => {
            let j = Json::doc(&v[0])?;
            let j = match v.get(1) {
                Some(p) => one(p)?.find(&j).first().map(|x| (*x).clone()),
                None => Some(j),
            };
            match (f, j) {
                (_, None) => Value::Null,
                ("json_length", Some(j)) => Value::Int(j.len() as i64),
                (_, Some(Json::Obj(o))) => Json::Arr(o.into_iter().map(|(k, _)| Json::Str(k)).collect()).value_of(),
                _ => Value::Null,
            }
        }
        "json_contains" => {
            let (j, c) = (Json::doc(&v[0])?, Json::doc(&v[1])?);
            match v.get(2) {
                None => Value::Bool(j.contains(&c)),
                Some(p) => one(p)?.find(&j).first().map_or(Value::Null, |x| Value::Bool(x.contains(&c))),
            }
        }
        "json_contains_path" => {
            let j = Json::doc(&v[0])?;
            let all = match v[1].to_string().to_ascii_lowercase().as_str() {
                "one" => false,
                "all" => true,
                _ => return Err("JSON_CONTAINS_PATH() takes 'one' or 'all' before its paths".into()),
            };
            let there = v[2..].iter().map(|p| Ok(!path(p)?.find(&j).is_empty())).collect::<Result<Vec<_>, String>>()?;
            Value::Bool(if all { there.iter().all(|x| *x) } else { there.iter().any(|x| *x) })
        }
        "json_set" | "json_insert" | "json_replace" => {
            if v.len() % 2 == 0 {
                return Err(format!("{}() takes a document, then paths and values in pairs", f.to_uppercase()));
            }
            let mut j = Json::doc(&v[0])?;
            for p in v[1..].chunks(2) {
                one(&p[0])?.set(&mut j, Json::of(&p[1]), f != "json_replace", f != "json_insert");
            }
            j.made()?
        }
        "json_remove" => {
            let mut j = Json::doc(&v[0])?;
            for p in &v[1..] {
                let p = one(p)?;
                if p.is_root() {
                    return Err("JSON_REMOVE() can't take out the whole document".into());
                }
                p.remove(&mut j);
            }
            j.value_of()
        }
        "json_merge_patch" => {
            let mut j = Json::doc(&v[0])?;
            for p in &v[1..] {
                j = j.patch(Json::doc(p)?);
            }
            j.made()?
        }
        _ => return Err(format!("{}() isn't a function this engine has yet", f.to_uppercase())),
    })
}
