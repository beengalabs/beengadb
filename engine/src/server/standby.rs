//! A standby server: it logs in to
//! another, takes every transaction of every database from it as they are
//! saved, and can take over. Until then it answers reads and refuses writes.
//!
//! The one sending answers two statements, for accounts with every right:
//!
//!   SEND PLACES WAIT <ms>            every database, and how far its log is safe:
//!                                    at once the first time, then once one moved
//!   SEND CHANGES OF <db> AFTER <n> '<hash>'   the transactions after the n first,
//!                                    refused (1236) if its log never had that hash there,
//!                                    and (1789) if that part of its history was deleted
//!   SEND BASE OF <db> PIECE <k>      then: all its rows as they were at one place in
//!                                    its log that is still there
//!
//! Neither waits for a write, and no write waits for them.

use super::*;
use crate::follow::Feed;
use crate::log::Hash;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

/// What is sent at a time, about.
const MOST: usize = 4 << 20;
const COUNT: u64 = 20_000;
/// MySQL's number for a replica that asks for what the source doesn't have.
const NOT_THERE: u16 = 1236;
/// MySQL's number for a replica that asks for what the source deleted.
const DELETED: u16 = 1789;
/// MySQL's number for a write to a server that takes none.
const READ_ONLY: u16 = 1290;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn unhex(s: &str) -> Option<Hash> {
    let v: Vec<u8> = (0..s.len() / 2).map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Option<_>>()?;
    v.try_into().ok()
}

pub(super) fn read_only() -> Fail {
    Fail(READ_ONLY, "HY000", "this server is a standby: it follows another and takes no writes. TAKE OVER makes it the main one, once the other is stopped".into())
}

// ---- The one that sends ---------------------------------------------------------

/// What a connection that sends has at hand.
#[derive(Default)]
pub(super) struct Sending {
    places: Option<Vec<(String, u64)>>,
    /// Not held on to: a database may be dropped while it is followed.
    feeds: HashMap<String, (std::sync::Weak<Base>, Feed)>,
    /// The base being sent: of which database, and how many pieces were.
    base: Option<(String, u64, crate::base::Sender)>,
}

/// What is known of a standby, for SHOW STANDBY.
pub(super) struct Sent {
    user: String,
    /// By database: transactions it said it has, bytes not yet asked for.
    has: BTreeMap<String, (u64, u64)>,
    heard: Instant,
}

impl Server {
    /// Every database and how far its log is safe. One not open since the
    /// start can't have changed: 0.
    fn places(&self) -> Vec<(String, u64)> {
        let names = self.base_names();
        let bases = self.bases.read().unwrap();
        names.into_iter().map(|n| { let at = bases.get(&n).and_then(|b| b.group.as_ref()).map_or(0, |g| g.synced()); (n, at) }).collect()
    }
}

impl Server {
    /// Whether a standby that is connected still lacks a good part of a database.
    pub(super) fn a_standby_is_behind(&self, name: &str) -> bool {
        self.sent.lock().unwrap().values().any(|s| s.heard.elapsed() < Duration::from_secs(60) && s.has.get(name).is_some_and(|(_, left)| *left > super::history::NEAR))
    }
}

impl Session<'_> {
    /// SEND ..., for a standby. The rows are bytes.
    pub(super) fn send_statement(&mut self, toks: &[Tok]) -> Result<Answer, Fail> {
        if !self.rights.is_all() {
            return Err(Fail(1227, "42000", "sending a standby its changes needs every right".into()));
        }
        let word = |i: usize| match toks.get(i) {
            Some(Tok::Word(w)) => w.as_str(),
            _ => "",
        };
        let number = |i: usize| match toks.get(i) {
            Some(Tok::Num(n)) => n.parse::<u64>().ok(),
            _ => None,
        };
        let wrong = || Fail(1064, "42000", "SEND PLACES WAIT <ms>, or SEND CHANGES OF <database> AFTER <n> '<hash>'".into());
        match (word(1), word(2)) {
            ("places", "wait") => {
                let until = Instant::now() + Duration::from_millis(number(3).ok_or_else(wrong)?.min(10_000));
                blocking();
                loop {
                    let now = self.server.places();
                    if self.sending.places.as_ref() != Some(&now) || Instant::now() >= until {
                        let rows = std::iter::once(self.server.main.clone().into_bytes()).chain(now.iter().map(|(n, at)| format!("{at} {n}").into_bytes())).collect();
                        self.sending.places = Some(now);
                        if let Some(s) = self.server.sent.lock().unwrap().get_mut(&self.conn_id) {
                            s.heard = Instant::now();
                        }
                        return Ok(Answer::Bytes(rows));
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
            ("changes", "of") => {
                let name = match toks.get(3) {
                    Some(Tok::Word(w) | Tok::Quoted(w)) => w.clone(),
                    _ => return Err(wrong()),
                };
                let (Some(n), "after", Some(Tok::Str(h))) = (number(5), word(4), toks.get(6)) else { return Err(wrong()) };
                let head = unhex(h).ok_or_else(wrong)?;
                // It reads files, for as long as a standby far behind needs.
                blocking();
                let r = self.changes(&name, n, &head);
                if r.is_err() {
                    self.sending.feeds.remove(&name);
                }
                r
            }
            ("base", "of") => {
                let name = match toks.get(3) {
                    Some(Tok::Word(w) | Tok::Quoted(w)) => w.clone(),
                    _ => return Err(wrong()),
                };
                let (Some(k), "piece") = (number(5), word(4)) else { return Err(wrong()) };
                blocking();
                self.whole(&name, k)
            }
            _ => Err(wrong()),
        }
    }

    /// All rows of a database, a piece after another. No rows: that was all.
    fn whole(&mut self, name: &str, k: u64) -> Result<Answer, Fail> {
        let bad = |e: std::io::Error| Fail(1105, "HY000", format!("the base of {name} can't be read to be sent: {e}"));
        if k == 0 {
            let base = self.server.base(name)?;
            let there = base.db.read().map_err(|_| stopped())?.base_file();
            let (path, keys) = there.ok_or_else(|| Fail(1105, "HY000", format!("{name} has no base")))?;
            self.sending.base = Some((name.to_string(), 0, crate::base::Sender::new(&path, &keys).map_err(bad)?));
        }
        let Some((_, at, s)) = self.sending.base.as_mut().filter(|(n, at, _)| n == name && *at == k) else {
            return Err(Fail(1105, "HY000", format!("piece {k} of the base of {name} isn't the next one")));
        };
        let pieces = s.next(MOST).map_err(bad)?;
        *at += pieces.len() as u64;
        if pieces.is_empty() {
            self.sending.base = None;
        }
        if let Some(s) = self.server.sent.lock().unwrap().get_mut(&self.conn_id) {
            s.heard = Instant::now();
        }
        Ok(Answer::Bytes(pieces))
    }

    fn changes(&mut self, name: &str, n: u64, head: &Hash) -> Result<Answer, Fail> {
        let base = self.server.base(name)?;
        let Some(group) = base.group.clone() else { return Err(Fail(1105, "HY000", "a standby can follow only with group commit on and a log that is synced: SERVER_GROUP_COMMIT, SERVER_FLUSH".into())) };
        let bad = |e: crate::log::LogError| Fail(1105, "HY000", format!("the log of {name} can't be read to be sent: {e}"));
        let upto = group.synced();
        // One dropped and made again under its name is another.
        let known = self.sending.feeds.get(name).is_some_and(|(b, f)| b.upgrade().is_some_and(|b| Arc::ptr_eq(&b, &base)) && f.at() == (n, *head));
        if !known {
            // A new base may take the old one's place, and the log before it go, just now.
            let mut tries = 0;
            let (feed, there) = loop {
                tries += 1;
                let feed = base.db.read().map_err(|_| stopped())?.feed_after_base().map_err(|e| bad(e.into()))?;
                let mut feed = feed.ok_or_else(|| Fail(1105, "HY000", format!("{name} isn't kept in a file, so it can't be followed")))?;
                if feed.at().0 > n {
                    return Err(Fail(DELETED, "HY000", format!("{name} here has no history before transaction {}, and the standby is at {n}", feed.at().0)));
                }
                match feed.go_to(upto, n, head) {
                    Err(crate::log::LogError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound && tries < 3 => continue,
                    r => break (feed, r.map_err(bad)?),
                }
            };
            if !there {
                return Err(Fail(NOT_THERE, "HY000", format!("{name} here never had these {n} transactions: the standby holds another database's, or changes this one never had")));
            }
            self.sending.feeds.insert(name.to_string(), (Arc::downgrade(&base), feed));
        }
        let feed = &mut self.sending.feeds.get_mut(name).expect("just looked").1;
        let bodies = feed.next(upto, COUNT, MOST).map_err(bad)?;
        let ((at, now), left) = (feed.at(), feed.left(upto));
        let mut sent = self.server.sent.lock().unwrap();
        let s = sent.entry(self.conn_id).or_insert_with(|| Sent { user: self.user.clone(), has: BTreeMap::new(), heard: Instant::now() });
        s.heard = Instant::now();
        s.has.insert(name.to_string(), (n, if bodies.is_empty() { left } else { left + bodies.iter().map(|b| b.len() as u64).sum::<u64>() }));
        let mut rows = vec![format!("{at} {} {left}", hex(&now)).into_bytes()];
        rows.extend(bodies);
        Ok(Answer::Bytes(rows))
    }

    /// SHOW STANDBY: on the main server the standbys logged in, on a standby itself.
    pub(super) fn show_standby(&self) -> Vec<Vec<Value>> {
        let text = |s: &str| Value::Text(s.to_string());
        let ago = |t: Instant| Value::Int(t.elapsed().as_secs() as i64);
        if let Some(f) = self.server.following.as_ref().filter(|f| f.on()) {
            let of = f.of.lock().unwrap();
            let one = |(n, s): (&String, &Of)| vec![text("follows"), text(n), Value::Int(s.at as i64), Value::Int(s.left as i64), s.heard.map_or(Value::Null, ago), text(s.why.as_deref().unwrap_or(""))];
            let mut rows: Vec<_> = of.iter().map(one).collect();
            if let Some(w) = &*f.why.lock().unwrap() {
                rows.push(vec![text("follows"), text(""), Value::Null, Value::Null, Value::Null, text(w)]);
            }
            return rows;
        }
        let sent = self.server.sent.lock().unwrap();
        sent.values().flat_map(|s| s.has.iter().map(|(n, (at, left))| vec![text(&format!("sent to {}", s.user)), text(n), Value::Int(*at as i64), Value::Int(*left as i64), ago(s.heard), text("")])).collect()
    }

    /// TAKE OVER: from here this server follows no one and takes writes.
    pub(super) fn take_over(&mut self) -> Result<Answer, Fail> {
        if !self.rights.is_all() {
            return Err(Fail(1227, "42000", "taking over needs every right".into()));
        }
        let Some(f) = self.server.following.as_ref().filter(|f| f.on()) else { return Err(Fail(1105, "HY000", "this server isn't a standby".into())) };
        // Written first: started again, it must not follow the old one.
        std::fs::write(&f.marker, "this server took over: it follows no one. Delete this file, and its data, before it is made a standby again\n")
            .and_then(|()| std::fs::File::open(&f.marker)?.sync_all())
            .and_then(|()| f.marker.parent().filter(|_| cfg!(unix)).map_or(Ok(()), |p| std::fs::File::open(if p.as_os_str().is_empty() { std::path::Path::new(".") } else { p })?.sync_all()))
            .map_err(|e| Fail(1105, "HY000", format!("{}: {e}", f.marker.display())))?;
        // Its main database is its own from here on.
        let _ = std::fs::remove_file(&f.accepted);
        // No database is opened or made meanwhile, and none is half way
        // through taking changes once its lock is had.
        let bases = self.server.bases.write().unwrap();
        f.off.store(true, Ordering::SeqCst);
        for b in bases.values() {
            b.lock()?.set_read_only(false);
        }
        drop(bases);
        self.server.note("STANDBY", "TOOK OVER");
        Ok(Answer::Done { affected: 0, last_id: None, matched: 0 })
    }
}

// ---- The one that follows --------------------------------------------------------

/// Whom to follow, and how.
pub struct Leader {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// None: not encrypted, for a test on this machine.
    pub tls: Option<Arc<rustls::ClientConfig>>,
    /// There once this server has taken over.
    pub marker: PathBuf,
}

impl Leader {
    /// TLS that trusts the certificates in a PEM file, or those browsers do.
    pub fn trust(ca: Option<&str>) -> Result<Arc<rustls::ClientConfig>, String> {
        use rustls::pki_types::pem::PemObject;
        let mut roots = rustls::RootCertStore::empty();
        match ca {
            Some(f) => {
                for c in rustls::pki_types::CertificateDer::pem_file_iter(f).map_err(|e| format!("{f}: {e}"))? {
                    roots.add(c.map_err(|e| format!("{f}: {e}"))?).map_err(|e| format!("{f}: {e}"))?;
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let c = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider())).with_safe_default_protocol_versions().map_err(|e| e.to_string())?;
        Ok(Arc::new(c.with_root_certificates(roots).with_no_client_auth()))
    }
}

#[derive(Default)]
struct Of {
    at: u64,
    /// Bytes the other has that this one hasn't.
    left: u64,
    heard: Option<Instant>,
    why: Option<String>,
}

pub(super) struct Following {
    leader: Leader,
    marker: PathBuf,
    /// There once a server it follows had its main database's history.
    accepted: PathBuf,
    off: AtomicBool,
    of: Mutex<BTreeMap<String, Of>>,
    /// Why there is no connection, if there is none.
    why: Mutex<Option<String>>,
}

impl Following {
    pub(super) fn on(&self) -> bool {
        !self.off.load(Ordering::SeqCst)
    }
    /// From here on this server's main database may be replaced by the other's.
    fn accept(&self) -> Result<(), Trouble> {
        if self.accepted.exists() {
            return Ok(());
        }
        std::fs::write(&self.accepted, "this server follows another: its main database may be replaced by that one's\n").map_err(|e| Trouble::Here(format!("{}: {e}", self.accepted.display())))
    }
}

impl Server {
    /// Whether this server follows another now.
    pub fn is_standby(&self) -> bool {
        self.following.as_ref().is_some_and(|f| f.on())
    }

    /// Be a standby (before serving; `follow` starts it). False if this
    /// server took over from its leader before: then it follows no one.
    pub fn stand_by(&mut self, leader: Leader) -> bool {
        if leader.marker.exists() {
            return false;
        }
        self.main_base().db.alone().unwrap().set_read_only(true);
        let accepted = leader.marker.with_extension("follows");
        self.following = Some(Following { accepted, marker: leader.marker.clone(), leader, off: AtomicBool::new(false), of: Default::default(), why: Mutex::new(Some("not connected yet".into())) });
        true
    }

    /// Follow, until this server takes over. For a thread of its own.
    pub fn follow(&self) {
        let Some(f) = &self.following else { return };
        let mut said = String::new();
        while f.on() {
            let Err(e) = self.follow_once(f) else { return };
            if e != said {
                eprintln!("beengad: standby: {e}. Trying again each second");
                self.note("STANDBY", &e);
                said.clone_from(&e);
            }
            *f.why.lock().unwrap() = Some(e);
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// Over one connection, for as long as it lasts.
    fn follow_once(&self, f: &Following) -> Result<(), String> {
        let l = &f.leader;
        let mut c = Client::open(l).map_err(|e| format!("{}:{}: {e}", l.host, l.port))?;
        // How far each database was when it was last asked for all of it.
        let mut asked: HashMap<String, u64> = HashMap::new();
        let mut first = true;
        while f.on() {
            let rows = c.query("SEND PLACES WAIT 1000")?;
            let line = |r: &Vec<u8>| String::from_utf8_lossy(r).to_string();
            let main = rows.first().map(line).ok_or("no answer to SEND PLACES")?;
            let places: Vec<(String, u64)> = rows[1..].iter().map(|r| line(r).split_once(' ').and_then(|(n, name)| Some((name.to_string(), n.parse().ok()?)))).collect::<Option<_>>().ok_or("an answer to SEND PLACES that can't be read")?;
            if first {
                eprintln!("beengad: standby: following {}:{}, {} database(s)", l.host, l.port, places.len());
                self.note("STANDBY", &format!("FOLLOWS {}:{}", l.host, l.port));
                (first, *f.why.lock().unwrap()) = (false, None);
            }
            // Those that moved, a piece of each in turn.
            let mut todo: Vec<&(String, u64)> = places.iter().filter(|(n, at)| asked.get(n) != Some(at)).collect();
            while !todo.is_empty() && f.on() {
                let mut again = Vec::new();
                for p in todo {
                    let mine = if p.0 == main { &self.main } else { &p.0 };
                    match self.take_some(f, &mut c, &p.0, mine, p.0 == main) {
                        Ok(true) => again.push(p),
                        Ok(false) => {
                            asked.insert(p.0.clone(), p.1);
                        }
                        Err(Trouble::Here(e)) => {
                            let mut of = f.of.lock().unwrap();
                            let o = of.entry(mine.clone()).or_default();
                            if o.why.as_ref() != Some(&e) {
                                eprintln!("beengad: standby: {mine}: {e}");
                                self.note("STANDBY", &format!("{mine}: {e}"));
                            }
                            o.why = Some(e);
                        }
                        Err(Trouble::Line(e)) => return Err(e),
                    }
                }
                todo = again;
            }
            let now = Instant::now();
            for (n, _) in &places {
                if let Some(o) = f.of.lock().unwrap().get_mut(if *n == main { &self.main } else { n }) {
                    o.heard = Some(now);
                }
            }
            for n in self.base_names() {
                if n != self.main && !places.iter().any(|(p, _)| *p == n) && f.on() {
                    // In use here: the next time round.
                    if self.put_aside(&n).is_ok() {
                        f.of.lock().unwrap().remove(&n);
                        asked.remove(&n);
                    }
                }
            }
        }
        Ok(())
    }

    /// Ask for one database's next changes and take them. Whether there may be more.
    fn take_some(&self, f: &Following, c: &mut Client, theirs: &str, mine: &str, main: bool) -> Result<bool, Trouble> {
        let here = |e: Fail| Trouble::Here(e.2);
        if main {
            // Another was to take its place, and something went wrong half way.
            self.main_again().map_err(here)?;
        } else {
            self.make_base(mine, true, true).map_err(here)?;
        }
        let base = self.base(mine).map_err(here)?;
        let (n, head) = base.db.read().map_err(|_| here(stopped()))?.head().ok_or_else(|| Trouble::Here("it has no log".into()))?;
        let rows = match c.query(&format!("SEND CHANGES OF `{theirs}` AFTER {n} '{}'", hex(&head))) {
            Ok(r) => r,
            Err(e) if c.said == Some(NOT_THERE) => {
                drop(base);
                if !main && self.put_aside(mine).is_ok() {
                    // Made again under its name, or this one went its own way: taken from the start.
                    return Ok(true);
                }
                return Err(Trouble::Here(format!("{e}. To follow, this server must start from an empty data file, or from a backup of the other")));
            }
            Err(e) if c.said == Some(DELETED) => {
                drop(base);
                // A main database with something in it goes only if this
                // server has followed before: it may be set up by mistake.
                if main && n > 0 && !f.accepted.exists() {
                    return Err(Trouble::Here(format!("{e}. This server never followed another, and its main database has rows: to follow, start from an empty data file, or from a backup of the other")));
                }
                // Before it is replaced: stopped right after, it must know that it follows.
                if main {
                    f.accept()?;
                }
                self.take_whole(c, theirs, mine, main)?;
                return Ok(true);
            }
            Err(e) if c.said.is_some() => return Err(Trouble::Here(e)),
            Err(e) => return Err(Trouble::Line(e)),
        };
        if main {
            f.accept()?;
        }
        let line = rows.first().map(|r| String::from_utf8_lossy(r).to_string()).unwrap_or_default();
        let mut w = line.split(' ');
        let (Some(at), Some(now), Some(left)) = (w.next().and_then(|x| x.parse::<u64>().ok()), w.next().and_then(unhex), w.next().and_then(|x| x.parse::<u64>().ok())) else {
            return Err(Trouble::Line("an answer to SEND CHANGES that can't be read".into()));
        };
        let bodies = &rows[1..];
        if at != n + bodies.len() as u64 {
            return Err(Trouble::Line(format!("{} transactions came after {n}, and the other says it is at {at}", bodies.len())));
        }
        if !bodies.is_empty() {
            let mut db = base.lock().map_err(here)?;
            // Looked at with the database held: TAKE OVER takes each in turn.
            if !f.on() {
                return Ok(false);
            }
            db.take_sent(bodies, &now).map_err(|e| here(e.into()))?;
            drop(db);
            base.woke();
            // What this server says it has next time must be safe.
            if let Some(g) = &base.group {
                g.wait(g.written()).map_err(|e| Trouble::Here(e.to_string()))?;
            }
        }
        let mut of = f.of.lock().unwrap();
        let o = of.entry(mine.to_string()).or_default();
        (o.at, o.left, o.why, o.heard) = (at, left, None, Some(Instant::now()));
        Ok(!bodies.is_empty())
    }
}

impl Server {
    /// Take all of a database at once, and put it in the place of what is here.
    fn take_whole(&self, c: &mut Client, theirs: &str, mine: &str, main: bool) -> Result<(), Trouble> {
        let here = |e: std::io::Error| Trouble::Here(e.to_string());
        let store = self.store.as_ref().ok_or_else(|| Trouble::Here("this server keeps nothing in files".into()))?;
        let (place, look) = store.coming().map_err(Trouble::Here)?;
        eprintln!("beengad: standby: {mine}: the other has no history from here on: taking all of its rows");
        let mut t = crate::base::Taker::new(&place.join("data"), &look).map_err(here)?;
        let (mut k, mut last) = (0u64, None);
        loop {
            let rows = match c.query(&format!("SEND BASE OF `{theirs}` PIECE {k}")) {
                Err(e) if c.said.is_some() => return Err(Trouble::Here(e)),
                r => r.map_err(Trouble::Line)?,
            };
            if rows.is_empty() || !self.is_standby() {
                break;
            }
            k += rows.len() as u64;
            for p in rows {
                if crate::base::Taker::is_last(&p) {
                    last = Some(p);
                } else {
                    t.take(&p).map_err(here)?;
                }
            }
        }
        let n = t.finish(&last.unwrap_or_default()).map_err(here)?;
        if self.swap_in(mine, &place, main).map_err(|e| Trouble::Here(e.2))? {
            self.note("STANDBY", &format!("{mine}: TAKEN WHOLE, {n} transactions"));
        }
        Ok(())
    }

    /// Put what came in the place of a database here. False: this server took
    /// over since, and nothing was changed.
    fn swap_in(&self, name: &str, place: &std::path::Path, main: bool) -> Result<bool, Fail> {
        let no = |e: String| Fail(1105, "HY000", format!("database {name}: {e}"));
        let store = self.store.as_ref().expect("looked at before");
        let old = self.base(name)?;
        loop {
            let mut bases = self.bases.write().unwrap();
            if !self.is_standby() {
                return Ok(false);
            }
            // Whoever reads in it ends first, and then finds it gone.
            old.gone.store(true, Ordering::SeqCst);
            if let Ok(db) = old.db.alone() {
                if db.checkpoint_running() {
                    drop((db, bases));
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                drop(db.close(Db::in_memory()));
            }
            old.woke();
            if main {
                store.install(place, None).map_err(no)?;
                bases.insert(name.to_string(), self.new_base(name, store.open_main().map_err(no)?));
            } else {
                bases.remove(name);
                store.install(place, Some(name)).map_err(no)?;
            }
            return Ok(true);
        }
    }

    /// The main database, if it was closed for another and that one didn't open.
    fn main_again(&self) -> Result<(), Fail> {
        if !self.main_base().gone.load(Ordering::SeqCst) {
            return Ok(());
        }
        let store = self.store.as_ref().expect("it was closed for a file");
        let mut bases = self.bases.write().unwrap();
        let db = store.open_main().map_err(|e| Fail(1105, "HY000", format!("database {}: {e}", self.main)))?;
        bases.insert(self.main.clone(), self.new_base(&self.main, db));
        Ok(())
    }
}

enum Trouble {
    /// With one database: the others go on.
    Here(String),
    /// With the connection.
    Line(String),
}

/// As much of the MySQL protocol as a standby needs, from the client's side.
struct Client {
    s: Box<dyn Both>,
    /// The number of the error the server answered last, if it did.
    said: Option<u16>,
}

trait Both: Read + Write + Send {}
impl<T: Read + Write + Send> Both for T {}

impl Client {
    fn open(l: &Leader) -> Result<Client, String> {
        use std::net::ToSocketAddrs;
        // A name may have several addresses, and the server listen on one of them.
        let mut why = "the name has no address".to_string();
        let found = (l.host.as_str(), l.port).to_socket_addrs().map_err(|e| e.to_string())?.find_map(|at| TcpStream::connect_timeout(&at, Duration::from_secs(5)).map_err(|e| why = e.to_string()).ok());
        let mut tcp = found.ok_or(why)?;
        // Longer than any wait asked for: past it the other is gone.
        tcp.set_read_timeout(Some(Duration::from_secs(30))).and_then(|()| tcp.set_write_timeout(Some(Duration::from_secs(30)))).and_then(|()| tcp.set_nodelay(true)).map_err(|e| e.to_string())?;
        read_packet(&mut tcp).map_err(|e| e.to_string())?;
        let caps: u32 = 0x1 | 0x4 | 0x200 | 0x2000 | 0x8000 | 0x80000 | if l.tls.is_some() { 0x800 } else { 0 };
        let mut hello = caps.to_le_bytes().to_vec();
        hello.extend((1u32 << 30).to_le_bytes());
        hello.push(45);
        hello.extend([0; 23]);
        let mut seq = 1;
        let mut s: Box<dyn Both> = match &l.tls {
            Some(config) => {
                let mut out = Vec::new();
                packet(&mut out, &mut seq, &hello);
                tcp.write_all(&out).map_err(|e| e.to_string())?;
                let name = rustls::pki_types::ServerName::try_from(l.host.clone()).map_err(|e| e.to_string())?;
                Box::new(rustls::StreamOwned::new(rustls::ClientConnection::new(Arc::clone(config), name).map_err(|e| e.to_string())?, tcp))
            }
            None => Box::new(tcp),
        };
        hello.extend(l.user.as_bytes());
        // Something for the first proof, so that the password is asked for.
        hello.push(0);
        hello.extend(if l.password.is_empty() { &[0][..] } else { &[1, 1][..] });
        hello.extend(b"caching_sha2_password\0");
        let mut out = Vec::new();
        packet(&mut out, &mut seq, &hello);
        s.write_all(&out).map_err(|e| e.to_string())?;
        loop {
            let (n, b) = read_packet(&mut s).map_err(|e| e.to_string())?;
            match b.first() {
                Some(0) => return Ok(Client { s, said: None }),
                Some(1) if b.get(1) == Some(&3) => {}
                Some(1) if b.get(1) == Some(&4) && l.tls.is_some() => {
                    let mut pw = l.password.clone().into_bytes();
                    pw.push(0);
                    let mut out = Vec::new();
                    packet(&mut out, &mut n.wrapping_add(1), &pw);
                    s.write_all(&out).map_err(|e| e.to_string())?;
                }
                Some(0xff) => return Err(refusal(&b).1),
                _ => return Err("a login that can't be read".into()),
            }
        }
    }

    /// One statement, and the first column of each row.
    fn query(&mut self, sql: &str) -> Result<Vec<Vec<u8>>, String> {
        self.said = None;
        let gone = |e: io::Error| format!("the connection was lost: {e}");
        let mut out = Vec::new();
        packet(&mut out, &mut 0, &[&[3], sql.as_bytes()].concat());
        self.s.write_all(&out).map_err(gone)?;
        let first = read_large(&mut self.s).map_err(gone)?;
        match first.first() {
            Some(0xff) => {
                let (code, why) = refusal(&first);
                self.said = Some(code);
                return Err(why);
            }
            Some(1) => {}
            _ => return Err("an answer that can't be read".into()),
        }
        // One column, the end of the columns, then rows.
        for _ in 0..2 {
            read_large(&mut self.s).map_err(gone)?;
        }
        let mut rows = Vec::new();
        loop {
            let b = read_large(&mut self.s).map_err(gone)?;
            if b.first() == Some(&0xfe) && b.len() < 9 {
                return Ok(rows);
            }
            let (n, at) = read_lenenc(&b).ok_or("a row that can't be read")?;
            rows.push(b.get(at..at + n as usize).ok_or("a row cut short")?.to_vec());
        }
    }
}

/// A packet of any size: a transaction may be larger than a statement may.
fn read_large(s: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut head = [0u8; 4];
        s.read_exact(&mut head)?;
        let len = u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize;
        let start = body.len();
        body.resize(start + len, 0);
        s.read_exact(&mut body[start..])?;
        if len < MAX_PAYLOAD {
            return Ok(body);
        }
    }
}

fn refusal(b: &[u8]) -> (u16, String) {
    (b.get(1..3).map_or(0, |c| u16::from_le_bytes([c[0], c[1]])), String::from_utf8_lossy(b.get(9..).unwrap_or(b"")).to_string())
}
