//! Data in and out: a MySQL dump read into a suggested schema and a
//! load script, CSV into INSERTs, and a database written out as SQL or CSV.
//!
//! Everything here makes plain SQL text. Loads then go through the server
//! like any statements, with its rights, transactions and log.

use crate::catalog::{OnDelete, Table};
use crate::db::{Db, Output};
use crate::sql::{self, Stmt, Tok};
use crate::types::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;

/// Rows in one INSERT statement of a load script or an export.
pub const BATCH: usize = 500;

// ---- Literals ---------------------------------------------------------------

/// Text as a quoted SQL literal this engine reads back exactly.
pub fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('\'');
    for c in s.chars() {
        match c {
            '\'' => o.push_str("''"),
            '\\' => o.push_str("\\\\"),
            c => o.push(c),
        }
    }
    o.push('\'');
    o
}

/// A name in backticks.
pub fn name(n: &str) -> String {
    format!("`{}`", n.replace('`', "``"))
}

/// A stored value as an SQL literal that puts the same value back.
pub fn literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Int(_) | Value::Dec { .. } | Value::Bool(_) => v.to_string(),
        // `{:?}` keeps an exponent for very large and small numbers, which
        // the lexer reads; `{}` would write hundreds of digits.
        Value::Double(x) => format!("{x:?}"),
        Value::Text(_) | Value::Date(_) | Value::Ts(_) | Value::Json(_) => quote(&v.to_string()),
    }
}

// ---- Splitting a dump into statements ---------------------------------------

/// The statements of a SQL script, comments taken out. Follows `DELIMITER`
/// lines as the mysql client does. MySQL's `/*! ... */` comments are taken
/// out too: in a dump they hold settings, views and routines.
pub fn split_statements(src: &str) -> Vec<String> {
    split_bytes(src.as_bytes()).into_iter().map(|s| String::from_utf8_lossy(&s).into_owned()).collect()
}

/// As `split_statements`, on bytes: a dump holds binary values that aren't text.
pub fn split_bytes(b: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut delim: Vec<u8> = b";".to_vec();
    let mut i = 0;
    let mut line_start = true;
    let push = |out: &mut Vec<Vec<u8>>, cur: &mut Vec<u8>| {
        let t = cur.trim_ascii();
        if !t.is_empty() {
            out.push(t.to_vec());
        }
        cur.clear();
    };
    while i < b.len() {
        let c = b[i];
        if line_start && cur.iter().all(|x| x.is_ascii_whitespace()) && b.len() - i >= 10 && b[i..i + 10].eq_ignore_ascii_case(b"delimiter ") {
            // DELIMITER xx at the start of a line, outside any statement text.
            let end = b[i..].iter().position(|x| *x == b'\n').map_or(b.len(), |e| i + e);
            let d = b[i + 10..end].trim_ascii();
            if !d.is_empty() {
                delim = d.to_vec();
            }
            i = end;
            cur.clear();
            continue;
        }
        line_start = c == b'\n';
        if c == b'\'' || c == b'"' || c == b'`' {
            cur.push(c);
            i += 1;
            while i < b.len() {
                let x = b[i];
                cur.push(x);
                i += 1;
                if x == b'\\' && c != b'`' && i < b.len() {
                    cur.push(b[i]);
                    i += 1;
                } else if x == c {
                    if b.get(i) == Some(&c) {
                        cur.push(c);
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        if c == b'#' || (c == b'-' && b.get(i + 1) == Some(&b'-') && b.get(i + 2).is_none_or(|x| x.is_ascii_whitespace())) {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            match b[i + 2..].windows(2).position(|w| w == b"*/") {
                Some(e) => i += e + 4,
                None => i = b.len(),
            }
            cur.push(b' ');
            continue;
        }
        if b[i..].starts_with(&delim) {
            push(&mut out, &mut cur);
            i += delim.len();
            continue;
        }
        cur.push(c);
        i += 1;
    }
    push(&mut out, &mut cur);
    out
}

// ---- A MySQL dump -----------------------------------------------------------

/// A value as a dump gives it.
#[derive(Clone, Debug, PartialEq)]
pub enum DumpVal {
    Null,
    /// A number, exactly as written.
    Num(String),
    Text(String),
    /// Bytes that aren't text: hex, bit strings, `_binary`, or not UTF-8.
    Bin(Vec<u8>),
}

impl DumpVal {
    fn sql(&self) -> Result<String, String> {
        Ok(match self {
            DumpVal::Null => "NULL".into(),
            DumpVal::Num(n) => n.clone(),
            DumpVal::Text(t) => quote(t),
            DumpVal::Bin(_) => return Err("binary data has no column type here yet".into()),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct MyCol {
    pub name: String,
    /// The type's first word, lower case: `int`, `varchar`, `enum`, ...
    pub ty: String,
    /// What is in the brackets after it: sizes, or ENUM and SET values.
    pub args: Vec<String>,
    pub unsigned: bool,
    pub nullable: bool,
    /// A plain default as SQL; `Some(None)` for an expression default dropped.
    pub default: Option<Option<String>>,
    pub auto_increment: bool,
    pub on_update: bool,
    pub comment: Option<String>,
    /// `AS (expr)`: the expression's SQL.
    pub generated: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct MyFk {
    pub name: Option<String>,
    pub cols: Vec<String>,
    pub table: String,
    pub refs: Vec<String>,
    /// `cascade`, `restrict`, `set null`, `no action`, `set default`.
    pub on_delete: String,
}

#[derive(Clone, Debug, Default)]
pub struct MyTable {
    pub name: String,
    pub cols: Vec<MyCol>,
    pub pk: Vec<String>,
    /// (name, columns, unique)
    pub indexes: Vec<(String, Vec<String>, bool)>,
    pub fks: Vec<MyFk>,
    pub checks: Vec<(Option<String>, String)>,
    pub comment: Option<String>,
    /// The table option AUTO_INCREMENT=n: the id MySQL would give next.
    pub auto_increment: Option<u64>,
    /// What was read but left out, said plainly.
    pub notes: Vec<String>,
}

impl MyTable {
    pub fn col(&self, n: &str) -> Option<&MyCol> {
        self.cols.iter().find(|c| c.name == n)
    }
}

/// Rows of one table, with the column names the INSERTs gave (None: all, in order).
#[derive(Clone, Debug, Default)]
pub struct MyRows {
    pub cols: Option<Vec<String>>,
    pub rows: Vec<Vec<DumpVal>>,
}

#[derive(Clone, Debug, Default)]
pub struct Dump {
    pub tables: Vec<MyTable>,
    pub rows: HashMap<String, Vec<MyRows>>,
    /// Statements read but not used: views, routines, ALTERs.
    pub notes: Vec<String>,
}

impl Dump {
    pub fn table(&self, n: &str) -> Option<&MyTable> {
        self.tables.iter().find(|t| t.name == n)
    }
    pub fn row_count(&self, n: &str) -> usize {
        self.rows.get(n).map_or(0, |v| v.iter().map(|r| r.rows.len()).sum())
    }
}

/// Reads a dump as `mysqldump` writes it. Binary columns are written as raw
/// bytes unless it was given --hex-blob, so the dump needn't be UTF-8: only
/// the values in INSERTs may be anything else.
pub fn read_mysql_dump(src: &[u8]) -> Result<Dump, String> {
    let mut d = Dump::default();
    for (n, raw) in split_bytes(src).iter().enumerate() {
        let lossy = String::from_utf8_lossy(raw);
        let head: Vec<String> = lossy.split_whitespace().take(4).map(|w| w.to_lowercase()).collect();
        let h = |i: usize| head.get(i).map(String::as_str).unwrap_or("");
        let at = |e: String| format!("statement {} ({}...): {e}", n + 1, lossy.chars().take(60).collect::<String>());
        let text = || std::str::from_utf8(raw).map_err(|_| at("this statement isn't UTF-8".into()));
        match (h(0), h(1)) {
            ("create", "table") => {
                let t = read_create(text()?).map_err(at)?;
                if d.table(&t.name).is_some() {
                    return Err(at(format!("table {} is made twice", t.name)));
                }
                d.tables.push(t);
            }
            ("insert", _) | ("replace", _) => {
                let (table, rows) = read_insert(raw).map_err(at)?;
                d.rows.entry(table).or_default().push(rows);
            }
            ("set", _) | ("lock", _) | ("unlock", _) | ("use", _) | ("drop", _) | ("start", _) | ("commit", _) | ("begin", _) => {}
            ("create", "database") | ("create", "schema") => {}
            ("alter", "table") if lossy.to_lowercase().contains("keys") && !lossy.to_lowercase().contains("foreign") => {}
            _ => d.notes.push(format!("not read: {}", lossy.chars().take(80).collect::<String>())),
        }
    }
    Ok(d)
}

/// A cursor over the tokens of one statement.
struct Cur {
    toks: Vec<Tok>,
    spans: Vec<(usize, usize)>,
    src: String,
    at: usize,
}

impl Cur {
    fn new(src: &str) -> Result<Cur, String> {
        let (toks, spans) = sql::lex_spans(src)?;
        Ok(Cur { toks, spans, src: src.to_string(), at: 0 })
    }
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }
    fn word(&mut self, w: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Word(x)) if x == w) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn words(&mut self, ws: &[&str]) -> bool {
        let save = self.at;
        for w in ws {
            if !self.word(w) {
                self.at = save;
                return false;
            }
        }
        true
    }
    fn sym(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(x)) if *x == s) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn expect_sym(&mut self, s: &str) -> Result<(), String> {
        if self.sym(s) {
            Ok(())
        } else {
            Err(format!("expected '{s}' but found {}", self.found()))
        }
    }
    fn found(&self) -> String {
        match self.peek() {
            None => "the end".into(),
            Some(Tok::Word(w)) | Some(Tok::Quoted(w)) | Some(Tok::Num(w)) => format!("'{w}'"),
            Some(Tok::Str(s)) => format!("'{s}'"),
            Some(Tok::Sym(s)) => format!("'{s}'"),
        }
    }
    fn name(&mut self) -> Result<String, String> {
        match self.peek().cloned() {
            Some(Tok::Word(w)) | Some(Tok::Quoted(w)) => {
                self.at += 1;
                // db.table: the table's name is what counts here.
                if self.sym(".") {
                    return self.name();
                }
                Ok(w)
            }
            _ => Err(format!("expected a name but found {}", self.found())),
        }
    }
    fn string(&mut self) -> Result<String, String> {
        match self.peek().cloned() {
            Some(Tok::Str(s)) => {
                self.at += 1;
                Ok(s)
            }
            _ => Err(format!("expected quoted text but found {}", self.found())),
        }
    }
    /// From an opening bracket to its match: the text inside.
    fn bracketed(&mut self) -> Result<String, String> {
        self.expect_sym("(")?;
        let from = self.at;
        let mut depth = 1;
        while depth > 0 {
            match self.peek() {
                None => return Err("a bracket is never closed".into()),
                Some(Tok::Sym("(")) => depth += 1,
                Some(Tok::Sym(")")) => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Ok(if self.at - 1 > from { self.src[self.spans[from].0..self.spans[self.at - 2].1].to_string() } else { String::new() })
    }
    /// `(a, b(10) DESC, ...)`: the names. None if one is an expression.
    fn name_list(&mut self) -> Result<Option<Vec<String>>, String> {
        self.expect_sym("(")?;
        let mut v = Vec::new();
        let mut plain = true;
        loop {
            if matches!(self.peek(), Some(Tok::Sym("("))) {
                self.bracketed()?;
                plain = false;
            } else {
                v.push(self.name()?);
                if matches!(self.peek(), Some(Tok::Sym("("))) {
                    self.bracketed()?; // a prefix length
                }
            }
            let _ = self.word("asc") || self.word("desc");
            if !self.sym(",") {
                break;
            }
        }
        self.expect_sym(")")?;
        Ok(plain.then_some(v))
    }
    /// Skips to the next ',' or ')' at this depth.
    fn skip_item(&mut self) {
        let mut depth = 0;
        while let Some(t) = self.peek() {
            match t {
                Tok::Sym("(") => depth += 1,
                Tok::Sym(")") if depth == 0 => return,
                Tok::Sym(")") => depth -= 1,
                Tok::Sym(",") if depth == 0 => return,
                _ => {}
            }
            self.at += 1;
        }
    }
}

fn read_create(st: &str) -> Result<MyTable, String> {
    let mut c = Cur::new(st)?;
    c.word("create");
    let _ = c.word("temporary");
    c.word("table");
    let _ = c.words(&["if", "not", "exists"]);
    let mut t = MyTable { name: c.name()?, ..Default::default() };
    if c.word("like") {
        return Err("CREATE TABLE ... LIKE isn't read: give the table's columns".into());
    }
    c.expect_sym("(")?;
    loop {
        read_item(&mut c, &mut t)?;
        if !c.sym(",") {
            break;
        }
    }
    c.expect_sym(")")?;
    // Table options: the comment and the next id are kept.
    while c.peek().is_some() {
        if c.word("comment") {
            c.sym("=");
            t.comment = Some(c.string()?);
        } else if c.word("auto_increment") {
            c.sym("=");
            if let Some(Tok::Num(n)) = c.peek().cloned() {
                c.at += 1;
                t.auto_increment = n.parse().ok();
            }
        } else {
            c.at += 1;
        }
    }
    Ok(t)
}

fn read_item(c: &mut Cur, t: &mut MyTable) -> Result<(), String> {
    let cname = if c.word("constraint") {
        match c.peek() {
            Some(Tok::Word(w)) if w == "primary" || w == "unique" || w == "foreign" || w == "check" => None,
            _ => Some(c.name()?),
        }
    } else {
        None
    };
    if c.words(&["primary", "key"]) {
        let _ = c.words(&["using", "btree"]) || c.words(&["using", "hash"]);
        t.pk = c.name_list()?.ok_or("a primary key on an expression")?;
        c.skip_item();
        return Ok(());
    }
    if c.words(&["foreign", "key"]) {
        if !matches!(c.peek(), Some(Tok::Sym("("))) {
            c.name()?;
        }
        let cols = c.name_list()?.ok_or("a foreign key on an expression")?;
        if !c.word("references") {
            return Err(format!("expected REFERENCES but found {}", c.found()));
        }
        let table = c.name()?;
        let refs = c.name_list()?.ok_or("a foreign key on an expression")?;
        let mut on_delete = "restrict".to_string();
        loop {
            if c.words(&["on", "delete"]) {
                on_delete = ref_action(c)?;
            } else if c.words(&["on", "update"]) {
                ref_action(c)?;
            } else if c.word("match") {
                c.at += 1;
            } else {
                break;
            }
        }
        t.fks.push(MyFk { name: cname, cols, table, refs, on_delete });
        c.skip_item();
        return Ok(());
    }
    if c.word("check") {
        let e = c.bracketed()?;
        let enforced = !c.words(&["not", "enforced"]);
        let _ = c.word("enforced");
        if enforced {
            t.checks.push((cname, e));
        } else {
            t.notes.push(format!("CHECK ({e}) was NOT ENFORCED in MySQL: left out"));
        }
        c.skip_item();
        return Ok(());
    }
    let fulltext = c.word("fulltext") || c.word("spatial");
    let unique = c.word("unique");
    if fulltext || unique || matches!(c.peek(), Some(Tok::Word(w)) if w == "key" || w == "index") {
        let _ = c.word("key") || c.word("index");
        let iname = if matches!(c.peek(), Some(Tok::Sym("("))) { None } else { Some(c.name()?) };
        let _ = c.words(&["using", "btree"]) || c.words(&["using", "hash"]);
        let cols = c.name_list()?;
        c.skip_item();
        let iname = iname.unwrap_or_else(|| cols.as_ref().and_then(|v| v.first().cloned()).unwrap_or_else(|| "ix".into()));
        match cols {
            _ if fulltext => t.notes.push(format!("FULLTEXT or SPATIAL index {iname} left out: no such index here")),
            None => t.notes.push(format!("index {iname} on an expression left out")),
            Some(cols) => t.indexes.push((iname, cols, unique)),
        }
        return Ok(());
    }
    read_col(c, t)
}

fn ref_action(c: &mut Cur) -> Result<String, String> {
    for a in [&["cascade"][..], &["restrict"], &["set", "null"], &["no", "action"], &["set", "default"]] {
        if c.words(a) {
            return Ok(a.join(" "));
        }
    }
    Err(format!("expected CASCADE, RESTRICT, SET NULL or NO ACTION but found {}", c.found()))
}

fn read_col(c: &mut Cur, t: &mut MyTable) -> Result<(), String> {
    let mut col = MyCol { name: c.name()?, nullable: true, ..Default::default() };
    col.ty = match c.peek().cloned() {
        Some(Tok::Word(w)) => {
            c.at += 1;
            w
        }
        _ => return Err(format!("column {}: expected a type but found {}", col.name, c.found())),
    };
    if col.ty == "double" {
        let _ = c.word("precision");
    }
    if col.ty == "character" || col.ty == "national" {
        let _ = c.word("varying") || c.word("char") || c.word("varchar");
    }
    if c.sym("(") {
        loop {
            match c.peek().cloned() {
                Some(Tok::Num(n)) => col.args.push(n),
                Some(Tok::Str(s)) => col.args.push(s),
                _ => return Err(format!("column {}: expected a size or a value but found {}", col.name, c.found())),
            }
            c.at += 1;
            if !c.sym(",") {
                break;
            }
        }
        c.expect_sym(")")?;
    }
    loop {
        if c.word("unsigned") {
            col.unsigned = true;
        } else if c.word("signed") || c.word("zerofill") || c.word("binary") || c.word("visible") || c.word("invisible") || c.word("auto_random") {
        } else if c.words(&["character", "set"]) || c.word("charset") || c.word("collate") {
            c.name()?;
        } else if c.words(&["not", "null"]) {
            col.nullable = false;
        } else if c.word("null") {
        } else if c.word("default") {
            col.default = Some(read_default(c)?);
        } else if c.word("auto_increment") {
            col.auto_increment = true;
        } else if c.words(&["on", "update"]) {
            col.on_update = true;
            c.name()?;
            if matches!(c.peek(), Some(Tok::Sym("("))) {
                c.bracketed()?;
            }
        } else if c.word("comment") {
            col.comment = Some(c.string()?);
        } else if c.words(&["primary", "key"]) || (c.word("key")) {
            t.pk = vec![col.name.clone()];
        } else if c.word("unique") {
            let _ = c.word("key");
            t.indexes.push((col.name.clone(), vec![col.name.clone()], true));
        } else if c.words(&["generated", "always"]) || matches!(c.peek(), Some(Tok::Word(w)) if w == "as") {
            c.word("as");
            col.generated = Some(c.bracketed()?);
            let _ = c.word("stored") || c.word("virtual");
        } else if c.word("check") {
            let e = c.bracketed()?;
            if !c.words(&["not", "enforced"]) {
                t.checks.push((None, e));
            }
        } else if c.word("references") {
            // MySQL reads a foreign key written on a column and does nothing with it.
            c.name()?;
            let _ = c.name_list()?;
            while c.words(&["on", "delete"]) || c.words(&["on", "update"]) {
                ref_action(c)?;
            }
        } else if c.word("srid") || c.word("storage") || c.word("column_format") {
            c.at += 1;
        } else {
            break;
        }
    }
    t.cols.push(col);
    Ok(())
}

/// A default: `Some(sql)` for a plain value, `None` for an expression.
fn read_default(c: &mut Cur) -> Result<Option<String>, String> {
    let neg = c.sym("-");
    Ok(match c.peek().cloned() {
        Some(Tok::Num(n)) => {
            c.at += 1;
            Some(if neg { format!("-{n}") } else { n })
        }
        Some(Tok::Str(s)) => {
            c.at += 1;
            Some(quote(&s))
        }
        Some(Tok::Word(w)) if w == "null" => {
            c.at += 1;
            Some("NULL".into())
        }
        Some(Tok::Word(w)) if w == "true" || w == "false" => {
            c.at += 1;
            Some(w)
        }
        Some(Tok::Word(w)) if w == "b" => {
            // b'0101'
            c.at += 1;
            let bits = c.string()?;
            Some(u64::from_str_radix(&bits, 2).map_err(|_| format!("b'{bits}' isn't a bit string"))?.to_string())
        }
        Some(Tok::Sym("(")) => {
            c.bracketed()?;
            None
        }
        Some(Tok::Word(_)) => {
            c.at += 1;
            if matches!(c.peek(), Some(Tok::Sym("("))) {
                c.bracketed()?;
            }
            None
        }
        _ => return Err(format!("expected a default but found {}", c.found())),
    })
}

/// `INSERT [IGNORE] INTO t [(cols)] VALUES (...),(...)`, read by hand: dumps
/// hold hex and `_binary` values the SQL lexer doesn't take.
fn read_insert(b: &[u8]) -> Result<(String, MyRows), String> {
    let st = String::from_utf8_lossy(b);
    let text = |from: usize, to: usize| String::from_utf8_lossy(&b[from..to]).into_owned();
    let mut i = 0;
    let ws = |i: &mut usize| {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };
    let word = |i: &mut usize| -> String {
        ws(i);
        let s = *i;
        while *i < b.len() && (b[*i].is_ascii_alphanumeric() || b[*i] == b'_') {
            *i += 1;
        }
        text(s, *i).to_lowercase()
    };
    let ident = |i: &mut usize| -> Result<String, String> {
        ws(i);
        let mut parts = Vec::new();
        loop {
            if b.get(*i) == Some(&b'`') {
                let mut s = Vec::new();
                *i += 1;
                loop {
                    match b.get(*i) {
                        None => return Err("a quoted name is never closed".into()),
                        Some(b'`') if b.get(*i + 1) == Some(&b'`') => {
                            s.push(b'`');
                            *i += 2;
                        }
                        Some(b'`') => {
                            *i += 1;
                            break;
                        }
                        Some(x) => {
                            s.push(*x);
                            *i += 1;
                        }
                    }
                }
                parts.push(String::from_utf8(s).map_err(|_| "a name isn't UTF-8")?.to_lowercase());
            } else {
                let s = *i;
                while *i < b.len() && (b[*i].is_ascii_alphanumeric() || b[*i] == b'_' || b[*i] == b'$' || b[*i] >= 0x80) {
                    *i += 1;
                }
                if s == *i {
                    return Err(format!("expected a name at '{}'", text(s, b.len()).chars().take(20).collect::<String>()));
                }
                parts.push(text(s, *i).to_lowercase());
            }
            if b.get(*i) == Some(&b'.') {
                *i += 1;
            } else {
                break;
            }
        }
        Ok(parts.pop().unwrap())
    };
    let first = word(&mut i);
    if first != "insert" && first != "replace" {
        return Err("not an INSERT".into());
    }
    let mut w = word(&mut i);
    while w == "ignore" || w == "low_priority" || w == "delayed" || w == "high_priority" {
        w = word(&mut i);
    }
    if w != "into" {
        return Err(format!("expected INTO but found '{w}'"));
    }
    let table = ident(&mut i)?;
    ws(&mut i);
    let mut cols = None;
    if b.get(i) == Some(&b'(') {
        i += 1;
        let mut v = Vec::new();
        loop {
            v.push(ident(&mut i)?);
            ws(&mut i);
            match b.get(i) {
                Some(b',') => i += 1,
                Some(b')') => {
                    i += 1;
                    break;
                }
                _ => return Err("expected ',' or ')' in the column list".into()),
            }
        }
        cols = Some(v);
    }
    let v = word(&mut i);
    if v != "values" && v != "value" {
        return Err(format!("expected VALUES but found '{v}' (INSERT ... SELECT isn't read from a dump)"));
    }
    let mut rows = Vec::new();
    loop {
        ws(&mut i);
        if b.get(i) != Some(&b'(') {
            return Err("expected '(' to start a row".into());
        }
        i += 1;
        let mut row = Vec::new();
        loop {
            ws(&mut i);
            row.push(read_value(b, &mut i)?);
            ws(&mut i);
            match b.get(i) {
                Some(b',') => i += 1,
                Some(b')') => {
                    i += 1;
                    break;
                }
                _ => return Err(format!("expected ',' or ')' after a value, at '{}'", text(i.min(b.len()), b.len()).chars().take(20).collect::<String>())),
            }
        }
        rows.push(row);
        ws(&mut i);
        if b.get(i) == Some(&b',') {
            i += 1;
            continue;
        }
        break;
    }
    ws(&mut i);
    let _ = &st;
    if i < b.len() {
        let rest: String = text(i, b.len()).chars().take(30).collect();
        if rest.to_lowercase().starts_with("on duplicate") {
            return Err("ON DUPLICATE KEY UPDATE isn't read from a dump".into());
        }
        return Err(format!("unexpected '{rest}' after the rows"));
    }
    Ok((table, MyRows { cols, rows }))
}

fn read_value(b: &[u8], i: &mut usize) -> Result<DumpVal, String> {
    let c = *b.get(*i).ok_or("a row is never closed")?;
    let text = |from: usize, to: usize| String::from_utf8_lossy(&b[from..to]).into_owned();
    let rest = text(*i, b.len().min(*i + 30));
    let lower3: String = rest.to_lowercase();
    if c == b'\'' || c == b'"' {
        let bytes = read_quoted(b, i)?;
        return Ok(match String::from_utf8(bytes) {
            Ok(s) => DumpVal::Text(s),
            Err(e) => DumpVal::Bin(e.into_bytes()),
        });
    }
    if lower3.starts_with("null") {
        *i += 4;
        return Ok(DumpVal::Null);
    }
    if lower3.starts_with("true") {
        *i += 4;
        return Ok(DumpVal::Num("1".into()));
    }
    if lower3.starts_with("false") {
        *i += 5;
        return Ok(DumpVal::Num("0".into()));
    }
    if lower3.starts_with("0x") {
        *i += 2;
        let s = *i;
        while *i < b.len() && b[*i].is_ascii_hexdigit() {
            *i += 1;
        }
        return Ok(DumpVal::Bin(unhex(&text(s, *i))?));
    }
    if (c == b'x' || c == b'X') && b.get(*i + 1) == Some(&b'\'') {
        *i += 1;
        let h = String::from_utf8(read_quoted(b, i)?).map_err(|_| "bad hex")?;
        return Ok(DumpVal::Bin(unhex(&h)?));
    }
    if (c == b'b' || c == b'B') && b.get(*i + 1) == Some(&b'\'') {
        *i += 1;
        let bits = String::from_utf8(read_quoted(b, i)?).map_err(|_| "bad bits")?;
        let n = u64::from_str_radix(&bits, 2).map_err(|_| format!("b'{bits}' isn't a bit string"))?;
        return Ok(DumpVal::Num(n.to_string()));
    }
    if c == b'_' {
        // A character set introducer: _binary '...', _utf8mb4 '...'.
        let s = *i;
        while *i < b.len() && (b[*i].is_ascii_alphanumeric() || b[*i] == b'_') {
            *i += 1;
        }
        let cs = text(s, *i).to_lowercase();
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
        let v = read_value(b, i)?;
        return Ok(match (cs.as_str(), v) {
            ("_binary", DumpVal::Text(t)) => DumpVal::Bin(t.into_bytes()),
            (_, v) => v,
        });
    }
    if c == b'-' || c == b'+' || c == b'.' || c.is_ascii_digit() {
        let s = *i;
        *i += 1;
        while *i < b.len() && (b[*i].is_ascii_digit() || b[*i] == b'.' || b[*i] == b'e' || b[*i] == b'E' || ((b[*i] == b'-' || b[*i] == b'+') && matches!(b[*i - 1], b'e' | b'E'))) {
            *i += 1;
        }
        let n = text(s, *i);
        let n = n.trim_start_matches('+');
        if n.parse::<f64>().is_err() {
            return Err(format!("'{n}' isn't a number"));
        }
        return Ok(DumpVal::Num(n.to_string()));
    }
    Err(format!("a value this reader doesn't know, at '{}'", rest.chars().take(20).collect::<String>()))
}

/// A quoted string with MySQL's escapes, from its opening quote.
fn read_quoted(b: &[u8], i: &mut usize) -> Result<Vec<u8>, String> {
    let q = b[*i];
    *i += 1;
    let mut s = Vec::new();
    loop {
        match b.get(*i) {
            None => return Err("a quoted value is never closed".into()),
            Some(&x) if x == q && b.get(*i + 1) == Some(&q) => {
                s.push(q);
                *i += 2;
            }
            Some(&x) if x == q => {
                *i += 1;
                return Ok(s);
            }
            Some(b'\\') => {
                let e = *b.get(*i + 1).ok_or("a quoted value is never closed")?;
                match e {
                    b'0' => s.push(0),
                    b'b' => s.push(8),
                    b'n' => s.push(b'\n'),
                    b'r' => s.push(b'\r'),
                    b't' => s.push(b'\t'),
                    b'Z' => s.push(26),
                    b'%' | b'_' => s.extend([b'\\', e]),
                    other => s.push(other),
                }
                *i += 2;
            }
            Some(&x) => {
                s.push(x);
                *i += 1;
            }
        }
    }
}

fn unhex(h: &str) -> Result<Vec<u8>, String> {
    if h.len() % 2 != 0 {
        return Err(format!("0x{h} has an odd number of digits"));
    }
    (0..h.len()).step_by(2).map(|k| u8::from_str_radix(&h[k..k + 2], 16).map_err(|_| format!("0x{h} isn't hex"))).collect()
}

// ---- The suggested schema ---------------------------------------------------

fn is_int(ty: &str) -> bool {
    matches!(ty, "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint")
}

/// The column type here for a MySQL column, and a note if it changed. None:
/// no type here holds it.
fn map_type(c: &MyCol) -> (Option<String>, Option<String>) {
    let u = if c.unsigned { " UNSIGNED" } else { "" };
    let a = |k: usize| c.args.get(k).cloned();
    let sized = |w: &str| match a(0) {
        Some(n) => format!("{w}({n})"),
        None => w.to_string(),
    };
    match c.ty.as_str() {
        "tinyint" | "smallint" | "int" | "bigint" => (Some(format!("{}{u}", c.ty.to_uppercase())), None),
        "integer" => (Some(format!("INT{u}")), None),
        "mediumint" => (Some(format!("INT{u}")), Some("MEDIUMINT became INT".into())),
        "decimal" | "numeric" | "dec" | "fixed" => {
            let p: u32 = a(0).and_then(|p| p.parse().ok()).unwrap_or(10);
            let s: u32 = a(1).and_then(|s| s.parse().ok()).unwrap_or(0);
            if p > 38 {
                (Some(format!("DECIMAL(38,{})", s.min(38))), Some(format!("DECIMAL({p},{s}) became DECIMAL(38,{}): 38 digits at most here", s.min(38))))
            } else {
                (Some(format!("DECIMAL({p},{s})")), None)
            }
        }
        "float" | "double" | "real" => (Some("DOUBLE".into()), (c.ty == "float").then(|| "FLOAT became DOUBLE".into())),
        "bool" | "boolean" => (Some("BOOL".into()), None),
        "bit" if a(0).as_deref().unwrap_or("1") == "1" => (Some("BOOL".into()), Some("BIT(1) became BOOL".into())),
        "bit" => (Some("BIGINT UNSIGNED".into()), Some(format!("BIT({}) became BIGINT UNSIGNED", a(0).unwrap_or_default()))),
        "char" | "nchar" | "character" => (Some(sized("CHAR")), None),
        "varchar" | "nvarchar" => (Some(sized("VARCHAR")), None),
        "tinytext" | "text" | "mediumtext" | "longtext" => (Some("TEXT".into()), None),
        "enum" => (Some(format!("ENUM({})", c.args.iter().map(|v| quote(v)).collect::<Vec<_>>().join(", "))), None),
        "set" => {
            let n: usize = c.args.iter().map(|v| v.chars().count() + 1).sum::<usize>().max(1);
            (Some(format!("VARCHAR({n})")), Some(format!("SET became VARCHAR({n}): its values aren't checked")))
        }
        "json" => (Some("JSON".into()), None),
        "time" => (Some("VARCHAR(17)".into()), Some("TIME became VARCHAR(17)".into())),
        "year" => (Some("SMALLINT".into()), Some("YEAR became SMALLINT".into())),
        "date" => (Some("DATE".into()), None),
        "datetime" | "timestamp" => (
            Some("TIMESTAMP".into()),
            Some(format!("{} became TIMESTAMP: the same value, shown with six digits after the seconds", c.ty.to_uppercase())),
        ),
        other => (None, Some(format!("{} ({}) left out: no such column type here yet", c.name, other.to_uppercase()))),
    }
}

/// One table of the suggestion.
#[derive(Clone, Debug, Default)]
pub struct Planned {
    pub name: String,
    pub parent: Option<String>,
    pub also: Vec<String>,
    /// The MySQL column whose values become `id`.
    pub id_from: Option<String>,
    pub sql: String,
    pub notes: Vec<String>,
}

/// The links each table can take: a single NOT NULL column pointing at
/// another table's id. (column, table, on delete).
fn linkable(d: &Dump, t: &MyTable) -> Vec<(String, String, String)> {
    let mut v = Vec::new();
    for fk in &t.fks {
        let [col] = fk.cols.as_slice() else { continue };
        let [r] = fk.refs.as_slice() else { continue };
        let Some(target) = d.table(&fk.table) else { continue };
        if target.name == t.name || id_col(target).as_deref() != Some(r.as_str()) {
            continue;
        }
        if t.col(col).is_none_or(|c| c.nullable) {
            continue;
        }
        if v.iter().any(|(_, tt, _): &(String, String, String)| *tt == target.name) {
            continue;
        }
        v.push((col.clone(), target.name.clone(), fk.on_delete.clone()));
    }
    v
}

/// A foreign key that isn't a link, as a line of CREATE TABLE, where the
/// engine can check it: a whole number that is another row's id.
fn key_line(d: &Dump, fk: &MyFk, c: &MyCol) -> Option<String> {
    let target = d.table(&fk.table)?;
    let to = fk.refs.first()?;
    let by_row = id_col(target).as_ref() == Some(to);
    let by_value = !by_row && target.col(to).is_some_and(|x| is_int(&x.ty) == is_int(&c.ty)) && (target.pk == [to.clone()] || target.indexes.iter().any(|(_, l, u)| *u && l == &[to.clone()]));
    if !(by_value || by_row && is_int(&c.ty)) || c.generated.is_some() {
        return None;
    }
    let to = if by_row { "id" } else { to };
    let does = match fk.on_delete.as_str() {
        "cascade" => " ON DELETE CASCADE",
        "set null" if c.nullable => " ON DELETE SET NULL",
        "restrict" | "no action" => "",
        _ => return None,
    };
    let named = fk.name.as_ref().map_or(String::new(), |n| format!("CONSTRAINT {} ", name(n)));
    Some(format!("  {named}FOREIGN KEY ({}) REFERENCES {} ({}){does}{}", name(&c.name), name(&fk.table), name(to), if c.nullable { "" } else { " PLAIN" }))
}

/// Whether the table's `id` is a column of its own: not a whole number, or
/// not the primary key.
fn own_id(t: &MyTable) -> bool {
    id_col(t).is_none() && t.col("id").is_some_and(|c| c.generated.is_some() || !is_int(&c.ty) || !t.pk.iter().any(|k| k == "id"))
}

/// The column whose values become `id`: a primary key of one whole-number column.
pub fn id_col(t: &MyTable) -> Option<String> {
    let [k] = t.pk.as_slice() else { return None };
    t.col(k).filter(|c| is_int(&c.ty) && c.generated.is_none()).map(|c| c.name.clone())
}

/// Each table's owner (`IN`) and links (`ALSO`), chosen as the design note says.
fn choose_links(d: &Dump) -> (BTreeMap<String, Option<String>>, BTreeMap<String, Vec<String>>, Vec<(String, String)>) {
    let mut parent: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut also: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut notes = Vec::new();
    for t in &d.tables {
        parent.insert(t.name.clone(), None);
        also.insert(t.name.clone(), Vec::new());
    }
    // Owners first: a cascade link that makes no loop of owners.
    for t in &d.tables {
        for (col, target, on_delete) in linkable(d, t) {
            if on_delete != "cascade" || parent[&t.name].is_some() {
                continue;
            }
            let mut at = Some(target.clone());
            let mut looped = false;
            while let Some(a) = at {
                if a == t.name {
                    looped = true;
                    break;
                }
                at = parent.get(&a).cloned().flatten();
            }
            if looped {
                notes.push((t.name.clone(), format!("{col} deletes with {target} in MySQL, but owning it would make a loop of owners: it is a link (ALSO)")));
                continue;
            }
            parent.insert(t.name.clone(), Some(target));
        }
    }
    for t in &d.tables {
        for (col, target, on_delete) in linkable(d, t) {
            if parent[&t.name].as_deref() == Some(target.as_str()) {
                continue;
            }
            if on_delete == "cascade" {
                notes.push((t.name.clone(), format!("{col}: ON DELETE CASCADE in MySQL; as a link (ALSO), a {target} row can't be deleted while this links to it")));
            }
            also.get_mut(&t.name).unwrap().push(target);
        }
    }
    // Links in a loop can't be loaded: each row needs the other first.
    loop {
        let order = load_order(&parent, &also);
        if order.len() == parent.len() {
            break;
        }
        let stuck: Vec<String> = parent.keys().filter(|k| !order.contains(k)).cloned().collect();
        let Some((t, target)) = stuck.iter().find_map(|t| also[t].iter().find(|a| stuck.contains(a)).map(|a| (t.clone(), a.clone()))) else { break };
        also.get_mut(&t).unwrap().retain(|a| *a != target);
        notes.push((t.clone(), format!("its link to {target} would make a loop of links, which can't be loaded: it is an ordinary column with a foreign key")));
    }
    (parent, also, notes)
}

/// Tables owners and linked tables first. Leaves out tables in a loop.
fn load_order(parent: &BTreeMap<String, Option<String>>, also: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut done: Vec<String> = Vec::new();
    let mut set: HashSet<String> = HashSet::new();
    loop {
        let mut moved = false;
        for (t, p) in parent {
            if set.contains(t) {
                continue;
            }
            let needs = p.iter().chain(also.get(t).into_iter().flatten());
            if needs.clone().all(|n| set.contains(n) || !parent.contains_key(n)) {
                set.insert(t.clone());
                done.push(t.clone());
                moved = true;
            }
        }
        if !moved {
            return done;
        }
    }
}

/// The owners above a table, nearest first.
fn owners_above(parent: &BTreeMap<String, Option<String>>, t: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut at = parent.get(t).cloned().flatten();
    while let Some(a) = at {
        if v.contains(&a) {
            break;
        }
        v.push(a.clone());
        at = parent.get(&a).cloned().flatten();
    }
    v
}

/// How a MySQL table's columns land here: MySQL name to the name here, for
/// every column that is loaded.
fn column_map(d: &Dump, t: &MyTable, parent: &Option<String>, also: &[String]) -> Vec<(String, String)> {
    let mut m = Vec::new();
    let id = id_col(t);
    for c in &t.cols {
        if c.generated.is_some() {
            continue;
        }
        if Some(&c.name) == id.as_ref() {
            m.push((c.name.clone(), "id".into()));
            continue;
        }
        let link = linkable(d, t).into_iter().find(|(col, target, _)| *col == c.name && (parent.as_ref() == Some(target) || also.contains(target)));
        if let Some((_, target, _)) = link {
            m.push((c.name.clone(), format!("{target}_id")));
            continue;
        }
        m.push((c.name.clone(), c.name.clone()));
    }
    m
}

/// The suggested schema for a dump, as SQL with notes.
pub fn suggest(d: &Dump) -> Vec<Planned> {
    let (parent, also, link_notes) = choose_links(d);
    let order = load_order(&parent, &also);
    let mut out = Vec::new();
    for tn in &order {
        let t = d.table(tn).unwrap();
        let p = parent[tn].clone();
        let a = also[tn].clone();
        let mut notes: Vec<String> = link_notes.iter().filter(|(x, _)| x == tn).map(|(_, n)| n.clone()).collect();
        let above = owners_above(&parent, tn);
        let id = id_col(t);
        match (&id, t.pk.as_slice()) {
            (Some(k), _) if k != "id" => notes.push(format!("primary key {k} becomes id: queries naming {k} must say id")),
            (None, []) => notes.push("no primary key: rows get a fresh id".into()),
            (None, [k]) if k == "id" => {}
            (None, pk) => notes.push(format!("primary key ({}) isn't one whole-number column: rows get a fresh id, and ({}) is kept with a UNIQUE INDEX", pk.join(", "), pk.join(", "))),
            _ => {}
        }
        let map = column_map(d, t, &p, &a);
        let made: HashSet<String> = above.iter().chain(a.iter()).map(|o| format!("{o}_id")).chain((!own_id(t)).then(|| "id".to_string())).collect();
        let mut lines = Vec::new();
        let mut keys: Vec<String> = Vec::new();
        let mut placed: HashMap<String, String> = HashMap::new();
        for c in &t.cols {
            let here = map.iter().find(|(f, _)| *f == c.name).map(|(_, h)| h.clone());
            if let Some(h) = &here {
                if made.contains(h) {
                    if *h != c.name {
                        let what = if h == "id" { "the id" } else { "the link" };
                        if !(h == "id" && id.as_deref() == Some(c.name.as_str()) && c.name != "id") {
                            notes.push(format!("{} is {what} {h} here", c.name));
                        }
                    }
                    placed.insert(c.name.clone(), h.clone());
                    continue;
                }
            }
            // A column named like one the engine makes, but not one of the links.
            if made.contains(&c.name) || above.iter().any(|o| format!("{o}_id") == c.name) {
                notes.push(format!("{} has the name of a column made here for an owner or link: left out, its values not checked against it", c.name));
                continue;
            }
            for fk in &t.fks {
                if fk.cols == [c.name.clone()] && !made.contains(here.as_deref().unwrap_or("")) {
                    let why = if fk.table == t.name {
                        "points at its own table"
                    } else if linkable(d, t).iter().any(|(col, _, _)| *col == c.name) {
                        "couldn't be a link (see above)"
                    } else if c.nullable {
                        "allows NULL"
                    } else {
                        "doesn't point at a table's id"
                    };
                    if let Some(l) = key_line(d, fk, c) {
                        notes.push(format!("{} is a foreign key to {} that {why}: not a link here, but checked as one", c.name, fk.table));
                        keys.push(l);
                    } else {
                        notes.push(format!("{} is a foreign key to {} that {why}: a plain column here, not checked", c.name, fk.table));
                    }
                }
            }
            let (ty, note) = map_type(c);
            notes.extend(note);
            let Some(ty) = ty else { continue };
            let mut l = format!("  {} {ty}", name(&c.name));
            if let Some(g) = &c.generated {
                l += &format!(" AS ({g}) STORED");
            }
            if !c.nullable {
                l += " NOT NULL";
            }
            match &c.default {
                Some(Some(v)) if v != "NULL" && c.generated.is_none() => l += &format!(" DEFAULT {v}"),
                Some(None) if !c.nullable && c.generated.is_none() => notes.push(format!(
                    "{}: its default is an expression, left out: it is NOT NULL, so an INSERT must now give it a value",
                    c.name
                )),
                Some(None) => notes.push(format!("{}: its default is an expression, left out", c.name)),
                _ => {}
            }
            if c.on_update {
                notes.push(format!("{}: ON UPDATE left out", c.name));
            }
            if c.auto_increment && Some(&c.name) != id.as_ref() {
                notes.push(format!("{}: AUTO_INCREMENT left out (only id counts up here)", c.name));
            }
            if let Some(cm) = &c.comment {
                l += &format!(" COMMENT {}", quote(cm));
            }
            lines.push(l);
            placed.insert(c.name.clone(), c.name.clone());
        }
        if id.is_none() && !t.pk.is_empty() {
            if t.pk.iter().all(|k| placed.get(k).is_some_and(|h| !made.contains(h))) {
                lines.push(format!("  UNIQUE INDEX `primary_key` ({})", t.pk.iter().map(|k| name(k)).collect::<Vec<_>>().join(", ")));
            }
        }
        for (iname, cols, unique) in &t.indexes {
            if cols.len() == 1 && Some(&cols[0]) == id.as_ref() {
                continue;
            }
            let here: Option<Vec<String>> = cols.iter().map(|c| placed.get(c).cloned()).collect();
            match here {
                None => notes.push(format!("index {iname} left out: a column of it isn't here")),
                Some(h) if h.iter().any(|c| made.contains(c)) => {
                    if !*unique {
                        // Rows are found by owner and link already.
                        continue;
                    }
                    notes.push(format!("unique index {iname} left out: it names an owner or link column"));
                }
                Some(h) => lines.push(format!(
                    "  {}INDEX {} ({})",
                    if *unique { "UNIQUE " } else { "" },
                    name(iname),
                    h.iter().map(|c| name(c)).collect::<Vec<_>>().join(", ")
                )),
            }
        }
        lines.append(&mut keys);
        for (cn, e) in &t.checks {
            match cn {
                Some(n) => lines.push(format!("  CONSTRAINT {} CHECK ({e})", name(n))),
                None => lines.push(format!("  CHECK ({e})")),
            }
        }
        notes.extend(t.notes.iter().cloned());
        let mut sql = format!("CREATE TABLE {}", name(tn));
        if let Some(p) = &p {
            sql += &format!(" IN {}", name(p));
        }
        if !a.is_empty() {
            sql += &format!(" ALSO {}", a.iter().map(|x| name(x)).collect::<Vec<_>>().join(", "));
        }
        if lines.is_empty() {
            notes.push("no columns of its own besides id and links".into());
        }
        sql += &format!(" (\n{}\n)", lines.join(",\n"));
        if let Some(cm) = &t.comment {
            if !cm.is_empty() {
                sql += &format!(" COMMENT {}", quote(cm));
            }
        }
        sql += ";";
        out.push(Planned { name: tn.clone(), parent: p, also: a, id_from: id, sql, notes });
    }
    out
}

/// The suggestion as a script the person reads and edits.
pub fn suggestion_text(d: &Dump) -> String {
    let mut s = String::from(
        "-- A BeengaDB schema suggested from a MySQL dump. Read it and change what you want:\n\
         -- table and column names, IN (owner) and ALSO (link), types, indexes.\n\
         -- Then make the load script from the dump and this file:\n\
         --   beengad --from-mysql <dump> --schema <this file> > load.sql\n\n",
    );
    for p in suggest(d) {
        s += &format!("-- {}: {} rows in the dump", p.name, d.row_count(&p.name));
        if let Some(o) = &p.parent {
            s += &format!(", stored with its {o}");
        }
        s += "\n";
        for n in &p.notes {
            s += &format!("--   {n}\n");
        }
        s += &p.sql;
        s += "\n\n";
    }
    for n in &d.notes {
        s += &format!("-- {n}\n");
    }
    s
}

// ---- The load script --------------------------------------------------------

/// A table of the confirmed schema.
struct Target {
    parent: Option<String>,
    also: Vec<String>,
    /// Columns a row can be given: id, the owner's and links' ids, its own
    /// columns that aren't worked out.
    cols: HashSet<String>,
    /// Owners above the parent: their `_id` columns are made, not given.
    above: Vec<String>,
}

/// The load script: the confirmed schema, then the dump's rows in batches,
/// owners first. Writes it to `out`; returns a line for each table loaded.
pub fn load_script(d: &Dump, schema: &str, drop_unplaced: bool, out: &mut dyn Write) -> Result<Vec<String>, String> {
    let stmts = sql::parse(schema).map_err(|e| format!("the schema: {e}"))?;
    let mut targets: BTreeMap<String, Target> = BTreeMap::new();
    for s in &stmts {
        match s {
            Stmt::CreateTable { name, parent, also, cols, .. } => {
                let mut cs: HashSet<String> = cols.iter().filter(|c| c.generated.is_none()).map(|c| c.name.clone()).collect();
                cs.insert("id".into());
                cs.extend(parent.iter().chain(also.iter()).map(|o| format!("{o}_id")));
                targets.insert(name.clone(), Target { parent: parent.clone(), also: also.clone(), cols: cs, above: Vec::new() });
            }
            Stmt::CreateIndex { .. } | Stmt::CreateTop { .. } => {}
            _ => return Err("the schema should hold only CREATE TABLE, CREATE INDEX and CREATE TOP LIST".into()),
        }
    }
    let parents: BTreeMap<String, Option<String>> = targets.iter().map(|(k, t)| (k.clone(), t.parent.clone())).collect();
    let alsos: BTreeMap<String, Vec<String>> = targets.iter().map(|(k, t)| (k.clone(), t.also.clone())).collect();
    for (k, t) in targets.iter_mut() {
        t.above = owners_above(&parents, k).into_iter().skip(1).collect();
    }
    let order = load_order(&parents, &alsos);
    if order.len() != targets.len() {
        return Err("the schema's owners or links go round in a loop".into());
    }
    // Where each dump column goes, before writing anything.
    let mut unplaced = Vec::new();
    // For each dump table: where each of its stored columns goes, in order.
    let mut plans: HashMap<String, Vec<Option<String>>> = HashMap::new();
    for t in &d.tables {
        let Some(tg) = targets.get(&t.name) else {
            if d.row_count(&t.name) > 0 || !drop_unplaced {
                unplaced.push(format!("table {} ({} rows)", t.name, d.row_count(&t.name)));
            }
            continue;
        };
        let id = id_col(t);
        let links = linkable(d, t);
        let mut cols = Vec::new();
        for c in &t.cols {
            if c.generated.is_some() {
                continue;
            }
            let here = if Some(&c.name) == id.as_ref() {
                Some("id".to_string())
            } else if let Some((_, target, _)) = links.iter().find(|(col, target, _)| *col == c.name && (tg.parent.as_ref() == Some(target) || tg.also.contains(target))) {
                Some(format!("{target}_id"))
            } else if tg.cols.contains(&c.name) {
                Some(c.name.clone())
            } else if tg.above.iter().any(|o| format!("{o}_id") == c.name) {
                // Made from the owner: the dump's value isn't given.
                None
            } else {
                unplaced.push(format!("column {}.{}", t.name, c.name));
                None
            };
            cols.push(here);
        }
        plans.insert(t.name.clone(), cols);
    }
    for n in d.rows.keys() {
        if d.table(n).is_none() {
            unplaced.push(format!("rows for {n}, a table the dump never makes"));
        }
    }
    if !unplaced.is_empty() && !drop_unplaced {
        return Err(format!(
            "these have no place in the schema, so their data wouldn't load: {}. Put them in the schema, or give --drop-unplaced to leave them out",
            unplaced.join(", ")
        ));
    }
    let w = |out: &mut dyn Write, s: &str| out.write_all(s.as_bytes()).map_err(|e| e.to_string());
    w(out, "-- Made by beengad --from-mysql: the schema, then the rows, owners first.\n")?;
    // A foreign key on an ordinary column may name a row that comes later.
    let keyed = stmts.iter().any(|s| matches!(s, Stmt::CreateTable { foreign, .. } if !foreign.is_empty()));
    if keyed {
        w(out, "SET FOREIGN_KEY_CHECKS = 0;\n")?;
    }
    w(out, schema.trim_end())?;
    if !schema.trim_end().ends_with(';') {
        w(out, ";")?;
    }
    w(out, "\n\n")?;
    let mut said = Vec::new();
    for tn in &order {
        let Some(t) = d.table(tn) else { continue };
        let Some(chunks) = d.rows.get(tn) else { continue };
        let all: Vec<String> = t.cols.iter().filter(|c| c.generated.is_none()).map(|c| c.name.clone()).collect();
        let plan = &plans[tn];
        let mut n = 0usize;
        for chunk in chunks {
            // Where each value of these INSERTs goes.
            let given: Vec<String> = match &chunk.cols {
                Some(c) => c.clone(),
                None => t.cols.iter().map(|c| c.name.clone()).collect(),
            };
            let mut pick: Vec<(usize, String)> = Vec::new();
            for (k, g) in given.iter().enumerate() {
                if let Some(pos) = all.iter().position(|a| a == g) {
                    if let Some(h) = &plan[pos] {
                        pick.push((k, h.clone()));
                    }
                } else if t.col(g).is_none() {
                    return Err(format!("rows for {tn} name a column {g} the table doesn't have"));
                }
            }
            if pick.is_empty() {
                continue;
            }
            let head = format!("INSERT INTO {} ({}) VALUES\n", name(tn), pick.iter().map(|(_, h)| name(h)).collect::<Vec<_>>().join(", "));
            for rows in chunk.rows.chunks(BATCH) {
                let mut s = head.clone();
                for (r, row) in rows.iter().enumerate() {
                    if row.len() != given.len() {
                        return Err(format!("a row for {tn} has {} values for {} columns", row.len(), given.len()));
                    }
                    let vals: Result<Vec<String>, String> = pick.iter().map(|(k, h)| row[*k].sql().map_err(|e| format!("{tn}.{h}: {e}"))).collect();
                    s += &format!("{}({})", if r == 0 { "" } else { ",\n" }, vals?.join(", "));
                }
                s += ";\n";
                w(out, &s)?;
                n += rows.len();
            }
        }
        said.push(format!("{tn}: {n} rows"));
    }
    // MySQL's next ids, where its ids became ours: an id deleted at the end
    // isn't given again here either.
    for tn in &order {
        let Some(t) = d.table(tn) else { continue };
        if let (Some(next), Some(_)) = (t.auto_increment, id_col(t)) {
            w(out, &format!("ALTER TABLE {} AUTO_INCREMENT = {next};\n", name(tn)))?;
        }
    }
    if keyed {
        w(out, "SET FOREIGN_KEY_CHECKS = 1;\n")?;
    }
    Ok(said)
}

// ---- CSV --------------------------------------------------------------------

/// The records of a CSV text (RFC 4180): fields in double quotes may hold
/// commas, quotes doubled and line breaks. A field written with no quotes and
/// nothing in it, or as `\N`, is NULL; `""` is empty text.
pub fn read_csv(src: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let mut out = Vec::new();
    let mut row: Vec<Option<String>> = Vec::new();
    let mut chars = src.chars().peekable();
    let mut line = 1;
    loop {
        // One field.
        let mut f = String::new();
        let mut quoted = false;
        if chars.peek() == Some(&'"') {
            quoted = true;
            chars.next();
            loop {
                match chars.next() {
                    None => return Err(format!("line {line}: a quoted field is never closed")),
                    Some('"') if chars.peek() == Some(&'"') => {
                        chars.next();
                        f.push('"');
                    }
                    Some('"') => break,
                    Some(c) => {
                        if c == '\n' {
                            line += 1;
                        }
                        f.push(c)
                    }
                }
            }
        }
        while let Some(&c) = chars.peek() {
            if c == ',' || c == '\n' || c == '\r' {
                break;
            }
            if quoted {
                return Err(format!("line {line}: text after a quoted field"));
            }
            f.push(c);
            chars.next();
        }
        row.push(if quoted { Some(f) } else if f.is_empty() || f == "\\N" { None } else { Some(f) });
        match chars.next() {
            Some(',') => continue,
            Some('\r') => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            Some('\n') => {}
            None => {
                if !(row.len() == 1 && row[0].is_none()) {
                    out.push(row);
                }
                return Ok(out);
            }
            Some(_) => unreachable!(),
        }
        line += 1;
        if !(row.len() == 1 && row[0].is_none()) {
            out.push(std::mem::take(&mut row));
        } else {
            row.clear();
        }
    }
}

/// A CSV file into INSERT statements for `table`. Its first line names the columns.
pub fn csv_to_sql(table: &str, src: &str, out: &mut dyn Write) -> Result<usize, String> {
    let mut recs = read_csv(src)?.into_iter();
    let head = recs.next().ok_or("the file is empty: its first line should name the columns")?;
    let cols: Vec<String> = head.into_iter().map(|h| h.unwrap_or_default().trim().to_lowercase()).collect();
    if cols.iter().any(|c| c.is_empty()) {
        return Err("a column in the first line has no name".into());
    }
    let head = format!("INSERT INTO {} ({}) VALUES\n", name(table), cols.iter().map(|c| name(c)).collect::<Vec<_>>().join(", "));
    let recs: Vec<Vec<Option<String>>> = recs.collect();
    for (b, rows) in recs.chunks(BATCH).enumerate() {
        let mut s = head.clone();
        for (r, row) in rows.iter().enumerate() {
            if row.len() != cols.len() {
                return Err(format!("record {} has {} fields, and the first line names {}", b * BATCH + r + 2, row.len(), cols.len()));
            }
            let vals: Vec<String> = row.iter().map(|v| v.as_deref().map_or("NULL".into(), quote)).collect();
            s += &format!("{}({})", if r == 0 { "" } else { ",\n" }, vals.join(", "));
        }
        s += ";\n";
        out.write_all(s.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(recs.len())
}

fn csv_field(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        v => {
            let s = match v {
                Value::Double(x) => format!("{x:?}"),
                other => other.to_string(),
            };
            if s.is_empty() || s.contains([',', '"', '\n', '\r']) || s == "\\N" || s.trim() != s {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s
            }
        }
    }
}

// ---- Export -----------------------------------------------------------------

/// A table's definition as SQL, with its indexes (name, columns, unique) as
/// `db.index_defs` gives them. SHOW CREATE TABLE answers with this too.
pub fn create_text(t: &Table, indexes: &[(String, Vec<String>, bool)]) -> String {
    let mut s = format!("CREATE TABLE `{}`", t.name);
    let named_link = |col: &str| t.fks.iter().find(|(_, c)| c == col).map_or(String::new(), |(n, _)| format!(" CONSTRAINT `{n}`"));
    if let Some(p) = &t.parent {
        s += &format!(" IN `{p}`");
        if let Some(n) = &t.owner_name {
            s += &format!(" AS `{}`", t.show(n));
        }
        s += &named_link(&t.owner_col().unwrap());
    }
    if !t.also.is_empty() {
        let named = |i: usize, a: &str| match t.also_names.get(i).cloned().flatten() {
            Some(n) => format!("`{a}` AS `{}`{}", t.show(&n), named_link(&n)),
            None => format!("`{a}`{}", named_link(&t.also_col(i))),
        };
        s += &format!(" ALSO {}", t.also.iter().enumerate().map(|(i, a)| named(i, a)).collect::<Vec<_>>().join(", "));
    }
    let mut cols: Vec<String> = t.id_name.iter().map(|n| format!("  `{}` BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY", t.show(n))).collect();
    cols.extend(t.columns.iter().map(|c| {
            let mut x = format!("  `{}` {}", t.show(&c.name), c.ty.sql_name());
            if let Some(g) = &c.generated {
                x += &format!(" AS ({g}) STORED");
            }
            if !c.nullable {
                x += " NOT NULL";
            }
            if let Some(f) = c.now {
                x += &if f == 0 { " DEFAULT CURRENT_TIMESTAMP".to_string() } else { format!(" DEFAULT CURRENT_TIMESTAMP({f})") };
            }
            if let Some(f) = c.on_update {
                x += &if f == 0 { " ON UPDATE CURRENT_TIMESTAMP".to_string() } else { format!(" ON UPDATE CURRENT_TIMESTAMP({f})") };
            }
            if let Some(d) = &c.default {
                x += &match d {
                    // MySQL takes a JSON default only in brackets.
                    Value::Json(j) => format!(" DEFAULT ({})", quote(j)),
                    Value::Text(_) | Value::Date(_) | Value::Ts(_) => format!(" DEFAULT '{}'", d.to_string().replace('\'', "''")),
                    Value::Bool(b) => format!(" DEFAULT {b}"),
                    other => format!(" DEFAULT {other}"),
                };
            }
            if let Some(cm) = &c.comment {
                x += &format!(" COMMENT '{}'", cm.replace('\'', "''"));
            }
            x
        }));
    for (name, ixcols, unique) in indexes {
        let list: Vec<String> = ixcols.iter().map(|c| format!("`{}`", t.show(c))).collect();
        if t.own_id() && name == "primary_key" {
            cols.push(format!("  PRIMARY KEY ({})", list.join(",")));
            continue;
        }
        cols.push(format!("  {}KEY `{name}` ({})", if *unique { "UNIQUE " } else { "" }, list.join(",")));
    }
    for k in &t.keys {
        let named = t.fks.iter().find(|(_, c)| *c == k.col).map_or(String::new(), |(n, _)| format!("CONSTRAINT `{n}` "));
        let does = if k.on_delete == OnDelete::Restrict { String::new() } else { format!(" ON DELETE {}", k.on_delete.sql()) };
        let follows = if k.follows { " ON UPDATE CASCADE" } else { "" };
        // Loaded into an empty database, a NOT NULL one could become a link.
        let plain = if t.columns.iter().any(|c| c.name == k.col && !c.nullable) { " PLAIN" } else { "" };
        cols.push(format!("  {named}FOREIGN KEY (`{}`) REFERENCES `{}` (`{}`){does}{follows}{plain}", t.show(&k.col), k.to, k.to_col));
    }
    for c in &t.checks {
        cols.push(format!("  CONSTRAINT `{}` CHECK ({})", c.name, c.sql));
    }
    s += &format!(" (\n{}\n)", cols.join(",\n"));
    if !t.order.is_empty() {
        s += &format!(" COLUMN ORDER ({})", t.order.iter().map(|c| format!("`{}`", t.show(c))).collect::<Vec<_>>().join(","));
    }
    if let Some(cm) = &t.comment {
        s += &format!(" COMMENT '{}'", cm.replace('\'', "''"));
    }
    s
}

/// The tables, owners and linked tables first.
fn tables_in_order(db: &Db) -> Vec<Table> {
    let parents: BTreeMap<String, Option<String>> = db.tables().map(|t| (t.name.clone(), t.parent.clone())).collect();
    let alsos: BTreeMap<String, Vec<String>> = db.tables().map(|t| (t.name.clone(), t.also.clone())).collect();
    load_order(&parents, &alsos).into_iter().filter_map(|n| db.table(&n).cloned()).collect()
}

fn rows_of(out: Result<Output, crate::db::Error>) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    match out.map_err(|e| e.to_string())? {
        Output::Rows { columns, rows } => Ok((columns.into_iter().map(|c| c.name).collect(), rows)),
        _ => Err("expected rows".into()),
    }
}

/// Every table, index, top list and row, as SQL that loads into an empty
/// database and gives the same tables, ids and rows. Returns a line a table.
pub fn export_sql(db: &mut Db, out: &mut dyn Write) -> Result<Vec<String>, String> {
    let w = |out: &mut dyn Write, s: &str| out.write_all(s.as_bytes()).map_err(|e| e.to_string());
    let tables = tables_in_order(db);
    w(out, "-- BeengaDB export: tables, owners first, then rows, then top lists.\n\n")?;
    // A foreign key on an ordinary column may name a row that comes later.
    let keyed = tables.iter().any(|t| !t.keys.is_empty());
    if keyed {
        w(out, "SET FOREIGN_KEY_CHECKS = 0;\n\n")?;
    }
    for t in &tables {
        w(out, &format!("{};\n\n", create_text(t, &db.index_defs(&t.name))))?;
    }
    let mut said = Vec::new();
    for t in &tables {
        // The engine's number for a row goes out only where it is the id.
        let mut cols: Vec<String> = if t.own_id() { Vec::new() } else { vec![t.row_name().to_string()] };
        cols.extend(t.owner_col());
        cols.extend((0..t.also.len()).map(|i| t.also_col(i)));
        cols.extend(t.columns.iter().filter(|c| c.generated.is_none()).map(|c| c.name.clone()));
        let list = cols.iter().map(|c| name(c)).collect::<Vec<_>>().join(", ");
        let (_, rows) = rows_of(db.execute(&format!("SELECT {list} FROM {} ORDER BY `{}`", name(&t.name), t.row_name())))?;
        let head = format!("INSERT INTO {} ({list}) VALUES\n", name(&t.name));
        for chunk in rows.chunks(BATCH) {
            let mut s = head.clone();
            for (r, row) in chunk.iter().enumerate() {
                s += &format!("{}({})", if r == 0 { "" } else { ",\n" }, row.iter().map(literal).collect::<Vec<_>>().join(", "));
            }
            s += ";\n";
            w(out, &s)?;
        }
        // Ids of rows deleted at the end aren't given again after a load.
        if t.own_id() {
            said.push(format!("{}: {} rows", t.name, rows.len()));
            continue;
        }
        let largest = rows.iter().filter_map(|r| match r[0] {
            Value::Int(n) => Some(n as u64),
            _ => None,
        });
        let after = largest.max().map_or(1, |m| m + 1);
        if let Some(next) = db.next_id(&t.name).filter(|n| *n > after) {
            w(out, &format!("ALTER TABLE {} AUTO_INCREMENT = {next};\n", name(&t.name)))?;
        }
        said.push(format!("{}: {} rows", t.name, rows.len()));
    }
    if keyed {
        w(out, "\nSET FOREIGN_KEY_CHECKS = 1;\n")?;
    }
    let (_, tops) = rows_of(db.execute("SHOW TOP LISTS"))?;
    if !tops.is_empty() {
        w(out, "\n")?;
    }
    for r in &tops {
        let txt = |v: &Value| v.to_string();
        let within = match &r[2] {
            Value::Null => String::new(),
            v => format!(" IN {}", name(&txt(v))),
        };
        w(out, &format!("CREATE TOP LIST {} ON {}{within} BY {};\n", name(&txt(&r[0])), name(&txt(&r[1])), txt(&r[3])))?;
    }
    // Stored procedures, as they were written, between DELIMITER lines so
    // the mysql client sends each whole.
    let procs: Vec<String> = db.procedures().map(|p| p.text.clone()).collect();
    if !procs.is_empty() {
        let delim = [";;", "$$", "//", "%%%%"].into_iter().find(|d| procs.iter().all(|t| !t.contains(d))).ok_or("no delimiter is free for the procedures")?;
        w(out, &format!("\nDELIMITER {delim}\n"))?;
        for t in &procs {
            w(out, &format!("{t} {delim}\n"))?;
        }
        w(out, "DELIMITER ;\n")?;
        said.push(format!("{} procedures", procs.len()));
    }
    Ok(said)
}

/// One table as CSV: a first line of column names, then a line a row in id order.
pub fn export_csv(db: &mut Db, table: &str, out: &mut dyn Write) -> Result<usize, String> {
    if db.table(table).is_none() {
        return Err(format!("no table {table}"));
    }
    let by = db.table(table).map_or("id", |t| t.row_name());
    let (cols, rows) = rows_of(db.execute(&format!("SELECT * FROM {} ORDER BY `{by}`", name(table))))?;
    let mut s = cols.join(",") + "\n";
    for row in &rows {
        s += &row.iter().map(csv_field).collect::<Vec<_>>().join(",");
        s += "\n";
        if s.len() > 1 << 20 {
            out.write_all(s.as_bytes()).map_err(|e| e.to_string())?;
            s.clear();
        }
    }
    out.write_all(s.as_bytes()).map_err(|e| e.to_string())?;
    Ok(rows.len())
}
