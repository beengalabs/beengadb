//! Questions in plain words. The model is told the tables the
//! asking account may read: their names, columns, types and descriptions,
//! never a row. It writes one SQL statement. The server shows it, runs a read
//! with the account's own rights, and keeps a change until the person sends
//! ASK CONFIRM. Every question, its SQL and what came of it go in the log.

use crate::db::{Db, Output};
use crate::sql::Stmt;
use crate::types::Value;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a model gave back.
#[derive(Clone, Debug, Default)]
pub struct Reply {
    /// The reply's text: a JSON object with "sql" and "note".
    pub text: String,
    /// The model that answered, as the API names it.
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Something that writes SQL from a question.
pub trait Model: Send + Sync {
    /// The model's name, for the log.
    fn name(&self) -> String;
    fn write(&self, system: &str, question: &str) -> Result<Reply, String>;
}

/// Limits on questions, for each account.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// Questions a day (by the server's clock, UTC).
    pub per_day: u64,
    /// The most stored rows the SQL may read, as EXPLAIN works it out
    /// before it runs. SQL over the limit isn't run.
    pub rows: u64,
}

impl Default for Caps {
    fn default() -> Caps {
        Caps { per_day: 100, rows: 1_000_000 }
    }
}

/// What the model is told before the question: how to answer, and the
/// tables this account may read. No rows.
pub fn system_prompt(db: &mut Db, may_read: &dyn Fn(&str) -> bool) -> String {
    let mut s = String::from(RULES);
    s.push_str("\nThe tables:\n");
    let names: Vec<String> = db.tables().map(|t| t.name.clone()).filter(|n| may_read(n)).collect();
    if names.is_empty() {
        s.push_str("(none: this account may not read any table)\n");
    }
    for name in names {
        let t = db.table(&name).unwrap().clone();
        s.push_str(&format!("\nTABLE {name}"));
        if let Some(p) = &t.parent {
            s.push_str(&format!(" IN {p}"));
        }
        if let Some(c) = &t.comment {
            s.push_str(&format!("  -- {c}"));
        }
        s.push('\n');
        if let Ok(Output::Rows { rows, .. }) = db.run(Stmt::Describe(name.clone())) {
            for r in rows {
                let text = |v: &Value| match v {
                    Value::Null => String::new(),
                    v => v.to_string(),
                };
                let (field, ty, null, note) = (text(&r[0]), text(&r[1]), text(&r[2]), text(&r[4]));
                let mut line = format!("  {field} {ty}{}", if null == "NO" { " NOT NULL" } else { "" });
                if !note.is_empty() {
                    line.push_str(&format!("  -- {note}"));
                }
                s.push_str(&line);
                s.push('\n');
            }
        }
        let ix = db.index_defs(&name);
        for (n, cols, unique) in ix {
            s.push_str(&format!("  {}INDEX {n} ({})\n", if unique { "UNIQUE " } else { "" }, cols.join(", ")));
        }
    }
    s
}

const RULES: &str = "You turn a person's question into one SQL statement for BeengaDB, a database that speaks MySQL's SQL.

Reply with a JSON object: {\"sql\": \"...\", \"note\": \"...\"}.
- sql: one statement, no semicolon. Use only the tables and columns listed below.
- If the question can't be answered from these tables, or isn't a question about the data, give \"sql\": null and say why in note.
- note: one short sentence for the person, about what the SQL does or any assumption you made.
- Read with SELECT unless the person clearly asks to add, change or remove rows; then write that INSERT, UPDATE or DELETE. It won't run until they confirm it. Never create, drop or alter tables.

How BeengaDB differs from MySQL:
- Every table has a column id, a whole number the database makes.
- A table IN another belongs to it: each row has the owner's id (customer_id for IN customer), and the ids of the owner's owners too. Join on those.
- GROUP BY is strict, as MySQL's ONLY_FULL_GROUP_BY: every column shown must be grouped on, inside an aggregate, or fixed by what's grouped on.
- No WITH, no RIGHT JOIN (swap the tables and use LEFT JOIN). Window functions: ROW_NUMBER, RANK and DENSE_RANK only.
- In a JSON column, read a value with col->>'$.name' (text) or col->'$.name' (JSON, for comparing numbers); lists with '$.list[0]' or JSON_CONTAINS(col, '1', '$.list').
- Text comparisons are exact: 'Oslo' isn't 'oslo'. Use LOWER() when the person's spelling may differ.
- Give columns readable names with AS when you compute them.
";

/// The reply's SQL (None when the model wrote none) and its note.
pub fn parse_reply(text: &str) -> Result<(Option<String>, String), String> {
    let j = Json::parse(text.trim()).map_err(|e| format!("the model's reply isn't the JSON asked for ({e})"))?;
    let note = match j.get("note") {
        Some(Json::Str(s)) => s.clone(),
        _ => String::new(),
    };
    match j.get("sql") {
        Some(Json::Str(s)) if !s.trim().is_empty() => Ok((Some(s.trim().trim_end_matches(';').trim().to_string()), note)),
        Some(Json::Null) | Some(Json::Str(_)) => Ok((None, note)),
        _ => Err("the model's reply has no \"sql\"".into()),
    }
}

// ---- The Anthropic API --------------------------------------------------------------

/// How the server proves who it is to the API.
#[derive(Clone)]
pub enum Auth {
    /// ANTHROPIC_API_KEY: sent as x-api-key.
    Key(String),
    /// ANTHROPIC_AUTH_TOKEN, such as from `ant auth print-credentials --access-token`: sent as a bearer token.
    Token(String),
}

/// Claude, through the Messages API over HTTPS.
pub struct Anthropic {
    pub model: String,
    pub auth: Auth,
    /// "low", "medium", "high": how hard the model thinks.
    pub effort: String,
    pub host: String,
    config: Arc<rustls::ClientConfig>,
}

impl Anthropic {
    pub fn new(model: &str, auth: Auth, effort: &str) -> Anthropic {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Anthropic { model: model.into(), auth, effort: effort.into(), host: "api.anthropic.com".into(), config: Arc::new(config) }
    }

    /// From ANTHROPIC_API_KEY, or ANTHROPIC_AUTH_TOKEN.
    pub fn from_env(model: &str, effort: &str) -> Result<Anthropic, String> {
        let auth = match (std::env::var("ANTHROPIC_API_KEY"), std::env::var("ANTHROPIC_AUTH_TOKEN")) {
            (Ok(k), _) if !k.is_empty() => Auth::Key(k),
            (_, Ok(t)) if !t.is_empty() => Auth::Token(t),
            _ => return Err("--ask needs ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN".into()),
        };
        Ok(Anthropic::new(model, auth, effort))
    }

    pub fn body(&self, system: &str, question: &str) -> String {
        let schema = r#"{"type":"object","properties":{"sql":{"anyOf":[{"type":"string"},{"type":"null"}]},"note":{"type":"string"}},"required":["sql","note"],"additionalProperties":false}"#;
        let fallback = if ["claude-opus-5-5", "claude-sonnet-5-5"].contains(&self.model.as_str()) { r#","fallbacks":"default""# } else { "" };
        format!(
            r#"{{"model":{},"max_tokens":8000,"system":[{{"type":"text","text":{},"cache_control":{{"type":"ephemeral"}}}}],"messages":[{{"role":"user","content":{}}}],"output_config":{{"effort":{},"format":{{"type":"json_schema","schema":{schema}}}}}{fallback}}}"#,
            json_str(&self.model),
            json_str(system),
            json_str(question),
            json_str(&self.effort)
        )
    }

    fn post(&self, body: &str) -> Result<(u16, String), String> {
        let server = rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(|e| e.to_string())?;
        let conn = rustls::ClientConnection::new(Arc::clone(&self.config), server).map_err(|e| e.to_string())?;
        let tcp = std::net::TcpStream::connect((self.host.as_str(), 443)).map_err(|e| format!("connecting to {}: {e}", self.host))?;
        tcp.set_read_timeout(Some(Duration::from_secs(120))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(30))).ok();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let auth = match &self.auth {
            Auth::Key(k) => format!("x-api-key: {k}"),
            Auth::Token(t) => format!("authorization: Bearer {t}"),
        };
        let beta = if body.contains(r#""fallbacks""#) { "anthropic-beta: server-side-fallback-2026-07-01\r\n" } else { "" };
        let head = format!(
            "POST /v1/messages HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\n{auth}\r\nanthropic-version: 2026-10-21\r\n{beta}content-length: {}\r\nconnection: close\r\n\r\n",
            self.host,
            body.len()
        );
        tls.write_all(head.as_bytes()).and_then(|_| tls.write_all(body.as_bytes())).and_then(|_| tls.flush()).map_err(|e| format!("sending to the API: {e}"))?;
        let mut raw = Vec::new();
        if let Err(e) = tls.read_to_end(&mut raw) {
            // Some servers close without TLS's goodbye; what came before it is whole.
            if e.kind() != std::io::ErrorKind::UnexpectedEof || raw.is_empty() {
                return Err(format!("reading the API's answer: {e}"));
            }
        }
        http_body(&raw)
    }
}

/// The status and body of an HTTP/1.1 response, chunked or not.
pub fn http_body(raw: &[u8]) -> Result<(u16, String), String> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("the API's answer has no end of headers")?;
    let head = String::from_utf8_lossy(&raw[..end]).to_string();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or("the API's answer has no status")?;
    let mut body = raw[end + 4..].to_vec();
    if head.lines().any(|l| l.to_ascii_lowercase().replace(' ', "") == "transfer-encoding:chunked") {
        let mut out = Vec::new();
        let mut at = 0;
        loop {
            let nl = body[at..].windows(2).position(|w| w == b"\r\n").ok_or("a chunk has no size line")? + at;
            let size_text = String::from_utf8_lossy(&body[at..nl]).to_string();
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "a chunk size isn't hex")?;
            if size == 0 {
                break;
            }
            let start = nl + 2;
            out.extend_from_slice(body.get(start..start + size).ok_or("a chunk is cut short")?);
            at = start + size + 2;
        }
        body = out;
    }
    Ok((status, String::from_utf8_lossy(&body).to_string()))
}

impl Model for Anthropic {
    fn name(&self) -> String {
        self.model.clone()
    }

    fn write(&self, system: &str, question: &str) -> Result<Reply, String> {
        let (status, body) = self.post(&self.body(system, question))?;
        let j = Json::parse(&body).map_err(|e| format!("the API's answer isn't JSON ({e})"))?;
        if status != 200 {
            let m = j.get("error").and_then(|e| e.get("message")).and_then(Json::as_str).unwrap_or("no message");
            return Err(format!("the API answered {status}: {m}"));
        }
        match j.get("stop_reason").and_then(Json::as_str) {
            Some("refusal") => return Err("the model declined this question".into()),
            Some("max_tokens") => return Err("the model's answer was cut off".into()),
            _ => {}
        }
        let mut text = String::new();
        if let Some(Json::Arr(blocks)) = j.get("content") {
            for b in blocks {
                if b.get("type").and_then(Json::as_str) == Some("text") {
                    text.push_str(b.get("text").and_then(Json::as_str).unwrap_or(""));
                }
            }
        }
        let n = |k: &str| j.get("usage").and_then(|u| u.get(k)).and_then(Json::as_u64).unwrap_or(0);
        Ok(Reply {
            text,
            model: j.get("model").and_then(Json::as_str).unwrap_or(&self.model).to_string(),
            input_tokens: n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens"),
            output_tokens: n("output_tokens"),
        })
    }
}

/// Replies given in order, for tests: no network. Keeps what it was asked.
#[derive(Default)]
pub struct Scripted {
    pub replies: Mutex<VecDeque<Result<String, String>>>,
    pub asked: Mutex<Vec<(String, String)>>,
}

impl Scripted {
    pub fn new(replies: &[&str]) -> Scripted {
        Scripted { replies: Mutex::new(replies.iter().map(|r| Ok(r.to_string())).collect()), asked: Mutex::new(Vec::new()) }
    }
}

impl Model for Scripted {
    fn name(&self) -> String {
        "scripted".into()
    }
    fn write(&self, system: &str, question: &str) -> Result<Reply, String> {
        self.asked.lock().unwrap().push((system.to_string(), question.to_string()));
        let r = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| Err("no reply left".into()))?;
        Ok(Reply { text: r, model: "scripted".into(), input_tokens: 0, output_tokens: 0 })
    }
}

// ---- A little JSON ------------------------------------------------------------------

/// JSON text for a string.
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Num(n) if *n >= 0.0 && n.fract() == 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Result<Json, String> {
        let b = s.as_bytes();
        let mut at = 0;
        let v = value(b, &mut at, 0)?;
        skip_ws(b, &mut at);
        if at != b.len() {
            return Err(format!("more after the value, at byte {at}"));
        }
        Ok(v)
    }
}

fn skip_ws(b: &[u8], at: &mut usize) {
    while *at < b.len() && matches!(b[*at], b' ' | b'\n' | b'\r' | b'\t') {
        *at += 1;
    }
}

fn value(b: &[u8], at: &mut usize, depth: usize) -> Result<Json, String> {
    if depth > 64 {
        return Err("nested too deep".into());
    }
    skip_ws(b, at);
    let lit = |at: &mut usize, w: &str, v: Json| {
        if b[*at..].starts_with(w.as_bytes()) {
            *at += w.len();
            Ok(v)
        } else {
            Err(format!("unexpected text at byte {at}"))
        }
    };
    match b.get(*at) {
        None => Err("the text ends early".into()),
        Some(b'n') => lit(at, "null", Json::Null),
        Some(b't') => lit(at, "true", Json::Bool(true)),
        Some(b'f') => lit(at, "false", Json::Bool(false)),
        Some(b'"') => Ok(Json::Str(string(b, at)?)),
        Some(b'[') => {
            *at += 1;
            let mut v = Vec::new();
            skip_ws(b, at);
            if b.get(*at) == Some(&b']') {
                *at += 1;
                return Ok(Json::Arr(v));
            }
            loop {
                v.push(value(b, at, depth + 1)?);
                skip_ws(b, at);
                match b.get(*at) {
                    Some(b',') => *at += 1,
                    Some(b']') => {
                        *at += 1;
                        return Ok(Json::Arr(v));
                    }
                    _ => return Err(format!("expected , or ] at byte {at}")),
                }
            }
        }
        Some(b'{') => {
            *at += 1;
            let mut m = Vec::new();
            skip_ws(b, at);
            if b.get(*at) == Some(&b'}') {
                *at += 1;
                return Ok(Json::Obj(m));
            }
            loop {
                skip_ws(b, at);
                if b.get(*at) != Some(&b'"') {
                    return Err(format!("expected a name at byte {at}"));
                }
                let k = string(b, at)?;
                skip_ws(b, at);
                if b.get(*at) != Some(&b':') {
                    return Err(format!("expected : at byte {at}"));
                }
                *at += 1;
                m.push((k, value(b, at, depth + 1)?));
                skip_ws(b, at);
                match b.get(*at) {
                    Some(b',') => *at += 1,
                    Some(b'}') => {
                        *at += 1;
                        return Ok(Json::Obj(m));
                    }
                    _ => return Err(format!("expected , or }} at byte {at}")),
                }
            }
        }
        Some(c) if *c == b'-' || c.is_ascii_digit() => {
            let start = *at;
            while *at < b.len() && matches!(b[*at], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                *at += 1;
            }
            let t = std::str::from_utf8(&b[start..*at]).unwrap();
            t.parse::<f64>().map(Json::Num).map_err(|_| format!("{t} isn't a number"))
        }
        Some(_) => Err(format!("unexpected text at byte {at}")),
    }
}

fn string(b: &[u8], at: &mut usize) -> Result<String, String> {
    *at += 1;
    let mut out: Vec<u8> = Vec::new();
    loop {
        match b.get(*at) {
            None => return Err("a string isn't closed".into()),
            Some(b'"') => {
                *at += 1;
                return String::from_utf8(out).map_err(|_| "a string isn't UTF-8".into());
            }
            Some(b'\\') => {
                *at += 1;
                let c = *b.get(*at).ok_or("a string isn't closed")?;
                *at += 1;
                match c {
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    b'/' => out.push(b'/'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'u' => {
                        let hex4 = |at: &mut usize| -> Result<u32, String> {
                            let h = b.get(*at..*at + 4).ok_or("a \\u escape is cut short")?;
                            *at += 4;
                            u32::from_str_radix(std::str::from_utf8(h).map_err(|_| "bad \\u escape")?, 16).map_err(|_| "bad \\u escape".into())
                        };
                        let mut cp = hex4(at)?;
                        if (0xD800..0xDC00).contains(&cp) {
                            if b.get(*at..*at + 2) != Some(b"\\u") {
                                return Err("half of a surrogate pair".into());
                            }
                            *at += 2;
                            let lo = hex4(at)?;
                            if !(0xDC00..0xE000).contains(&lo) {
                                return Err("half of a surrogate pair".into());
                            }
                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                        } else if (0xDC00..0xE000).contains(&cp) {
                            return Err("half of a surrogate pair".into());
                        }
                        let ch = char::from_u32(cp).ok_or("a \\u escape isn't a character")?;
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => return Err(format!("bad escape \\{}", c as char)),
                }
            }
            Some(c) if *c < 0x20 => return Err("a control character inside a string".into()),
            Some(c) => {
                out.push(*c);
                *at += 1;
            }
        }
    }
}
