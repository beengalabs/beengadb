//! The server: the MySQL protocol in front of the engine, with encrypted
//! connections, accounts and rights. Built with the `server` feature.
//!
//! A connection takes the database for one statement at a time; what its
//! transaction holds is kept by the engine, and a statement that
//! needs what another transaction holds waits for it here.

pub mod accounts;
pub mod ask;
pub mod backups;
pub mod history;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod crew;
pub mod limits;
mod line;
mod put_back;
pub mod standby;
pub mod wire;

use crate::db::{Conn, Db, Error, OutCol, Output};
use crate::sql::{self, Stmt, Tok};
use crate::types::Value;
use accounts::{Access, Rights, Users};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use wire::*;

pub const VERSION: &str = "8.0.40-beengadb-0.0.1";

/// How connections are encrypted, if they are.
pub struct Tls {
    pub config: Arc<rustls::ServerConfig>,
    pub required: bool,
}

impl Tls {
    /// From PEM files. `groups` picks the key exchange: "hybrid" for
    /// X25519MLKEM768 alone, "classical" for X25519 alone, otherwise the
    /// hybrid first, then X25519, then P-256 and P-384: MySQL 8.0's own
    /// client offers no other. TLS 1.3 only.
    pub fn from_files(cert: &str, key: &str, groups: Option<&str>, required: bool) -> Result<Tls, String> {
        use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
        use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
        let certs: Vec<CertificateDer> = CertificateDer::pem_file_iter(cert)
            .map_err(|e| format!("{cert}: {e}"))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("{cert}: {e}"))?;
        let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{key}: {e}"))?;
        let mut provider = default_provider();
        provider.kx_groups = match groups {
            Some("hybrid") => vec![kx_group::X25519MLKEM768],
            Some("classical") => vec![kx_group::X25519],
            _ => vec![kx_group::X25519MLKEM768, kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
        };
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| format!("the certificate and its key: {e}"))?;
        Ok(Tls { config: Arc::new(config), required })
    }
}

/// Where databases other than the main one are kept: found, made and
/// taken away by name. Without one, they are kept in memory only.
pub trait Store: Send + Sync {
    /// The databases there are, besides the main one.
    fn names(&self) -> Vec<String>;
    /// Open a database; with `create`, make it first. A database that
    /// isn't there, and isn't to be made, is `Ok(None)`.
    fn open(&self, name: &str, create: bool) -> Result<Option<Db>, String>;
    /// Take a database away for good: its files are deleted.
    fn remove(&self, name: &str) -> Result<(), String>;
    /// Take a database away, its files kept elsewhere.
    fn put_aside(&self, name: &str) -> Result<(), String> {
        self.remove(name)
    }
    /// Bring a database out of a backup, opened and found whole, to a place
    /// beside the others. `None`: the backup's main one. Gives the place.
    fn bring(&self, _backup: &std::path::Path, _name: Option<&str>) -> Result<std::path::PathBuf, String> {
        Err("this server can't put one database back".into())
    }
    /// Give what was brought its name. One there already is put aside.
    fn settle(&self, _place: &std::path::Path, _name: &str) -> Result<(), String> {
        Err("this server can't put one database back".into())
    }
    /// For a standby: an empty folder for a database it is sent whole, and
    /// what opens this server's files.
    fn coming(&self) -> Result<(std::path::PathBuf, crate::base::Look), String> {
        Err("this server can't be sent a whole database".into())
    }
    /// Give what was sent its name, or make it the main one (`None`). What is
    /// there already is put aside.
    fn install(&self, _place: &std::path::Path, _name: Option<&str>) -> Result<(), String> {
        Err("this server can't be sent a whole database".into())
    }
    /// The main database, opened again from its files.
    fn open_main(&self) -> Result<Db, String> {
        Err("this server can't be sent a whole database".into())
    }
}

/// One database: its engine, and what statements on it wait on.
pub struct Base {
    pub name: String,
    /// Plain reads share it, and so do small writes; every other
    /// statement has it to itself.
    pub db: Arc<crate::turns::Turns<Db>>,
    /// Statements that need it to themselves take turns.
    line: line::Line<Db, Step>,
    /// Reads since the last write, about, up to `WRITES_ABOUT`.
    reads: AtomicU32,
    turns: Arc<Turns>,
    /// Group commit: commits wait here, outside the lock, for a sync that covers them.
    group: Option<Arc<crate::log::Group>>,
    held: limits::Held,
    /// Another was put in its place: whoever is in it has to connect again.
    gone: std::sync::atomic::AtomicBool,
}

/// What connections waiting for another's transaction wait on.
#[derive(Default)]
struct Turns {
    /// Counts the statements that ran while another waited on a transaction,
    /// and wakes those waiting: a blocked one tries again.
    turn: Mutex<u64>,
    wake: Condvar,
    /// Statements waiting for another connection's transaction now.
    waiting: std::sync::atomic::AtomicUsize,
}

/// What came of trying to run a statement beside others.
enum Beside {
    Came(Step),
    /// It changed nothing. `begin`: its transaction is still to be opened.
    Not { begin: bool },
}

/// What came of running a statement once, with the database.
enum Step {
    Ran {
        r: Result<Output, Fail>,
        /// How far the log must be written for it; 0 if it wrote nothing.
        upto: u64,
        /// A transaction that held something ended.
        ended: bool,
        /// The statement, done with: for its own connection to drop, not
        /// whoever has the database.
        _litter: Option<Stmt>,
    },
    /// It needs what these connections hold. `seen`: the count of turns then.
    Blocked { on: Vec<Conn>, seen: u64 },
}

impl Step {
    fn upto(&self) -> u64 {
        match self {
            Step::Ran { upto, .. } => *upto,
            Step::Blocked { .. } => 0,
        }
    }
}

// On a thread that serves many connections: what it must not wait for itself.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crew::{blocking, in_crew, owed, sender, sends, turn};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn blocking() {}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sender() -> Option<line::To<Db, Step>> {
    None
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn turn() {}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn in_crew() -> bool {
    false
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn owed(_: &Option<Arc<crate::log::Group>>, _: u64) -> bool {
    false
}

/// Whether an account may run a statement, by the tables there are now.
fn allowed(db: &Db, rights: &Rights, stmt: &Stmt) -> Result<(), Fail> {
    if db.is_read_only() && !matches!(stmt, Stmt::Select(_) | Stmt::Checkpoint) {
        let t = db.touches(stmt);
        if t.schema || !t.write.is_empty() {
            return Err(standby::read_only());
        }
    }
    // An account with every right may do whatever the tables are.
    if rights.full() {
        return Ok(());
    }
    let t = db.touches(stmt);
    if t.schema {
        return Err(Fail(1142, "42000", "creating and dropping tables needs every right".to_string()));
    }
    for (list, access) in [(&t.read, Access::Read), (&t.write, Access::Write)] {
        if let Some(x) = list.iter().find(|x| !rights.may(access, x)) {
            let what = if access == Access::Read { "reading" } else { "writing" };
            return Err(Fail(1142, "42000", format!("{what} {x} isn't allowed for this account")));
        }
    }
    Ok(())
}

/// Whether a statement is expected to be short, so another connection may
/// run it with its own: one whose shape was short the last time, a small
/// INSERT of plain values, and the ends of a transaction. One that assigns
/// an @variable has no shape, so it is always run by its own connection,
/// on whose thread those are kept.
fn quick(stmt: &Stmt, fill: Option<&sql::Fill>) -> bool {
    match stmt {
        Stmt::Begin | Stmt::Commit => true,
        Stmt::Insert { source: sql::InsertSource::Values(rows), on_dup: None, .. } if rows.len() <= 16 => rows.iter().flatten().all(|e| matches!(e, sql::Expr::Lit(_) | sql::Expr::Default)),
        _ => fill.is_some_and(|f| f.shape.took.load(Ordering::Relaxed) < QUICK_MICROS),
    }
}

/// What each connection keeps for reading ahead: most messages fit.
const READ_AHEAD: usize = 4096;

/// A statement shorter than this may be run for another connection.
const QUICK_MICROS: u32 = 300;

/// Names the server keeps for itself: not databases that can be made.
const SYSTEM_BASES: [&str; 4] = ["information_schema", "performance_schema", "mysql", "sys"];

/// A database name: 1 to 64 letters, digits or _, not starting with a
/// digit; kept in lower case, as table names are.
pub fn base_name(name: &str) -> Result<String, String> {
    let n = name.to_lowercase();
    if n.is_empty() || n.len() > 64 || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || n.starts_with(|c: char| c.is_ascii_digit()) {
        return Err(format!("{name:?} can't be a database name: 1 to 64 letters, digits or _, not starting with a digit"));
    }
    Ok(n)
}

/// A connection's bytes, encrypted or not.
enum Wire {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(s) => s.read(buf),
            Wire::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(s) => s.write(buf),
            Wire::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Wire::Plain(s) => s.flush(),
            Wire::Tls(s) => s.flush(),
        }
    }
}

/// A connection counted in by `Server::admit`.
struct Held<'a> {
    server: &'a Server,
    user: String,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut c = self.server.conns.lock().unwrap();
        if let Some(n) = c.get_mut(&self.user) {
            *n -= 1;
            if *n == 0 {
                c.remove(&self.user);
            }
        }
    }
}

pub struct Server {
    /// Connections logged in now, by account.
    conns: Mutex<HashMap<String, usize>>,
    /// The most connections at once, in all and for one account (SERVER_MAX_CONNECTIONS, SERVER_ACCOUNT_CONNECTIONS).
    pub max_conns: Option<usize>,
    pub max_account_conns: Option<usize>,
    /// The databases open now, by name. The main one, from the data file the
    /// server was started on, is always here; others open when first used.
    bases: std::sync::RwLock<std::collections::BTreeMap<String, Arc<Base>>>,
    /// The main database's name, `beenga` unless set.
    pub main: String,
    pub store: Option<Box<dyn Store>>,
    /// Databases opened later get group commit too.
    group_on: bool,
    pub tls: Option<Tls>,
    /// The accounts, reloaded from `users_file` when it changes.
    users: std::sync::RwLock<Option<Arc<Users>>>,
    users_file: Option<String>,
    /// When the accounts file was last looked at, and what it looked like then.
    users_seen: Mutex<(Instant, Option<(std::time::SystemTime, u64)>)>,
    /// Failed logins in a row, by "name:" or "addr:", and until when each is refused.
    failures: Mutex<HashMap<String, (u32, Option<Instant>)>>,
    /// Failed logins in a row before a name is refused for `login_lock`. An
    /// address, which many people may share, is refused after four times as many.
    pub login_failures: u32,
    pub login_lock: Duration,
    /// How long a statement waits for another connection's transaction.
    pub lock_wait: Duration,
    /// Connections that have set FOREIGN_KEY_CHECKS to 0.
    loose: Mutex<std::collections::HashSet<u32>>,
    /// Those whose sql_mode has NO_AUTO_VALUE_ON_ZERO, as a mysqldump file sets it.
    keeps_zero: Mutex<std::collections::HashSet<u32>>,
    /// Whether any connection is in either: asked before each statement, and mostly none is.
    odd: [AtomicBool; 2],
    /// Where logins, encryption and statements are noted, if anywhere.
    pub log: Option<String>,
    /// The model that writes SQL for ASK, if there is one.
    pub model: Option<Arc<dyn ask::Model>>,
    pub caps: ask::Caps,
    /// Changes the model suggested, waiting for ASK CONFIRM: by question
    /// number, with the account that asked. Not kept across a restart.
    pending: Mutex<HashMap<u64, (String, Stmt)>>,
    next_conn: AtomicU32,
    /// The standbys that follow this server, by connection.
    sent: Mutex<std::collections::BTreeMap<u32, standby::Sent>>,
    /// The server this one follows, if it is a standby or was one.
    following: Option<standby::Following>,
    /// Backups it takes by itself, if it was told to.
    pub backups: Option<backups::Backups>,
    /// Old history is deleted by itself, if set.
    pub history: Option<history::History>,
    /// Limits of one account's own, read again from `limits_file` when it changes.
    limits: std::sync::RwLock<Arc<limits::Limits>>,
    limits_file: Option<String>,
    limits_seen: Mutex<limits::Stamp>,
    /// Held while a database is put back from a backup: one at a time.
    putting: Mutex<()>,
}

/// What a connection has set about how its statements run.
#[derive(Clone, Copy)]
struct How {
    key_checks: bool,
    keeps_zero: bool,
}

impl Server {
    /// SET FOREIGN_KEY_CHECKS for one connection.
    fn set_key_checks(&self, conn: u32, on: bool) {
        if let Ok(mut l) = self.loose.lock() {
            if on {
                l.remove(&conn);
            } else {
                l.insert(conn);
            }
            self.odd[0].store(!l.is_empty(), Ordering::SeqCst);
        }
    }
    /// SET sql_mode with or without NO_AUTO_VALUE_ON_ZERO, for one connection.
    fn set_keeps_zero(&self, conn: u32, on: bool) {
        if let Ok(mut l) = self.keeps_zero.lock() {
            if on {
                l.insert(conn);
            } else {
                l.remove(&conn);
            }
            self.odd[1].store(!l.is_empty(), Ordering::SeqCst);
        }
    }
    fn how(&self, conn: u32) -> How {
        let [loose, keeps] = [&self.odd[0], &self.odd[1]].map(|x| x.load(Ordering::SeqCst));
        How {
            key_checks: !loose || self.loose.lock().map_or(true, |l| !l.contains(&conn)),
            keeps_zero: keeps && self.keeps_zero.lock().map_or(true, |l| l.contains(&conn)),
        }
    }

    pub fn new(db: Db, tls: Option<Tls>, users: Option<Users>) -> Server {
        let main = "beenga".to_string();
        Server {
            conns: Mutex::new(HashMap::new()),
            max_conns: None,
            max_account_conns: None,
            bases: std::sync::RwLock::new([(main.clone(), Arc::new(Base::new(&main, db, false)))].into_iter().collect()),
            main,
            store: None,
            group_on: false,
            tls,
            users: std::sync::RwLock::new(users.map(Arc::new)),
            users_file: None,
            users_seen: Mutex::new((Instant::now(), None)),
            failures: Mutex::new(HashMap::new()),
            login_failures: 5,
            login_lock: Duration::from_secs(60),
            lock_wait: Duration::from_secs(10),
            loose: Mutex::new(Default::default()),
            keeps_zero: Mutex::new(Default::default()),
            odd: Default::default(),
            log: None,
            model: None,
            caps: ask::Caps::default(),
            pending: Mutex::new(HashMap::new()),
            next_conn: AtomicU32::new(1),
            sent: Default::default(),
            following: None,
            backups: None, history: None,
            limits: Default::default(),
            limits_file: None,
            limits_seen: Mutex::new(None),
            putting: Mutex::new(()),
        }
    }

    /// Call the main database something else (before serving).
    pub fn rename_main(&mut self, name: &str) -> Result<(), String> {
        let name = base_name(name)?;
        let bases = self.bases.get_mut().unwrap();
        let mut b = bases.remove(&self.main).expect("the main database");
        let only = Arc::get_mut(&mut b).expect("not yet shared");
        only.name = name.clone();
        only.db.alone().unwrap().set_name(&name);
        bases.insert(name.clone(), b);
        self.main = name;
        Ok(())
    }

    /// The main database.
    pub fn main_base(&self) -> Arc<Base> {
        Arc::clone(&self.bases.read().unwrap()[&self.main])
    }

    /// A database by name, opened if it isn't yet: 1049 if there's no such database.
    fn base(&self, name: &str) -> Result<Arc<Base>, Fail> {
        let unknown = || Fail(1049, "42000", format!("Unknown database '{name}'"));
        let name = base_name(name).map_err(|_| unknown())?;
        if let Some(b) = self.bases.read().unwrap().get(&name) {
            return Ok(Arc::clone(b));
        }
        let Some(store) = &self.store else { return Err(unknown()) };
        let mut bases = self.bases.write().unwrap();
        if let Some(b) = bases.get(&name) {
            return Ok(Arc::clone(b));
        }
        let db = store.open(&name, false).map_err(|e| Fail(1105, "HY000", format!("database {name}: {e}")))?.ok_or_else(unknown)?;
        let b = self.new_base(&name, db);
        bases.insert(name, Arc::clone(&b));
        Ok(b)
    }

    /// The database a connection starts in: the one it named, or the main one.
    /// An account kept to one database lands there, and the database is made
    /// at its first login. Naming another is refused.
    fn landing(&self, rights: &Rights, user: &str, named: Option<&str>) -> Result<Arc<Base>, Fail> {
        match (&rights.home, named) {
            (Some(h), Some(n)) if n.to_lowercase() != *h => Err(Fail(1044, "42000", format!("Access denied for user '{user}' to database '{n}'"))),
            (Some(h), _) => {
                self.create_base(h, true)?;
                self.base(h)
            }
            (None, Some(n)) => self.base(n),
            (None, None) => Ok(self.main_base()),
        }
    }

    /// Count a connection in, unless the server or the account has as many
    /// as it may. It is counted out when what this returns is dropped.
    fn admit(&self, user: &str) -> Result<Held<'_>, Fail> {
        let most = self.limits.read().unwrap().of(user).connections.or(self.max_account_conns);
        let mut c = self.conns.lock().unwrap();
        let total: usize = c.values().sum();
        if self.max_conns.is_some_and(|m| total >= m) {
            return Err(Fail(1040, "08004", "Too many connections".into()));
        }
        let mine = c.entry(user.to_string()).or_insert(0);
        if most.is_some_and(|m| *mine >= m) {
            let n = *mine;
            if n == 0 {
                c.remove(user);
            }
            return Err(Fail(1203, "42000", format!("User {user} already has more than 'max_user_connections' active connections")));
        }
        *mine += 1;
        Ok(Held { server: self, user: user.to_string() })
    }

    /// Every database's name, the main one included, in order.
    fn base_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.bases.read().unwrap().keys().cloned().collect();
        if let Some(store) = &self.store {
            names.extend(store.names());
        }
        names.sort();
        names.dedup();
        names
    }

    /// Whether there is a database of this name, open or not. With the list
    /// held, so that none is half made or half gone.
    fn is_there(&self, bases: &std::collections::BTreeMap<String, Arc<Base>>, name: &str) -> bool {
        bases.contains_key(name) || self.store.as_ref().is_some_and(|s| s.names().iter().any(|n| n == name))
    }

    /// With the list of databases held, so that TAKE OVER misses none.
    fn new_base(&self, name: &str, mut db: Db) -> Arc<Base> {
        db.set_read_only(self.is_standby());
        let held = self.hold_new(name, &mut db);
        Arc::new(Base { held, ..Base::new(name, db, self.group_on) })
    }

    fn create_base(&self, name: &str, if_not_exists: bool) -> Result<bool, Fail> {
        if self.is_standby() {
            let there = base_name(name).is_ok_and(|n| self.base_names().contains(&n));
            return if there && if_not_exists { Ok(false) } else { Err(standby::read_only()) };
        }
        self.make_base(name, if_not_exists, false)
    }

    /// CREATE DATABASE. Whether it was made (false: it was there, and that was allowed).
    /// `follows`: for a standby, and so not once it took over.
    fn make_base(&self, name: &str, if_not_exists: bool, follows: bool) -> Result<bool, Fail> {
        let name = base_name(name).map_err(|m| Fail(1102, "42000", m))?;
        // Held from the look to the end: a database being made is asked for
        // by others already, and would be opened a second time.
        let mut bases = self.bases.write().unwrap();
        if follows && !self.is_standby() {
            return Ok(false);
        }
        if SYSTEM_BASES.contains(&name.as_str()) || self.is_there(&bases, &name) {
            return if if_not_exists { Ok(false) } else { Err(Fail(1007, "HY000", format!("Can't create database '{name}'; database exists"))) };
        }
        let db = match &self.store {
            Some(store) => store.open(&name, true).map_err(|e| Fail(1105, "HY000", format!("database {name}: {e}")))?.expect("made"),
            None => Db::in_memory(),
        };
        bases.insert(name.clone(), self.new_base(&name, db));
        drop(bases);
        self.note("DATABASE", &format!("CREATED {name}"));
        Ok(true)
    }

    /// DROP DATABASE: its files are deleted. Not the main one, and not while
    /// another connection is using it. `mine` is the dropping connection's
    /// own database, which it may be dropping.
    fn drop_base(&self, name: &str, if_exists: bool, mine: &Arc<Base>) -> Result<bool, Fail> {
        if self.is_standby() {
            return Err(standby::read_only());
        }
        self.take_base(name, if_exists, mine, false)
    }

    /// For a standby: the one it follows has it no more, or has another.
    fn put_aside(&self, name: &str) -> Result<(), Fail> {
        self.take_base(name, true, &self.main_base(), true).map(drop)
    }

    fn take_base(&self, name: &str, if_exists: bool, mine: &Arc<Base>, aside: bool) -> Result<bool, Fail> {
        let unknown = || Fail(1008, "HY000", format!("Can't drop database '{name}'; database doesn't exist"));
        let Ok(name) = base_name(name) else { return if if_exists { Ok(false) } else { Err(unknown()) } };
        if name == self.main || SYSTEM_BASES.contains(&name.as_str()) {
            return Err(Fail(1105, "HY000", format!("{name} is the server's main database, kept in its data file: it can't be dropped")));
        }
        loop {
            if !self.is_there(&self.bases.read().unwrap(), &name) {
                return if if_exists { Ok(false) } else { Err(unknown()) };
            }
            let b = match self.base(&name) {
                // Dropped by another since.
                Err(Fail(1049, ..)) => continue,
                r => r?,
            };
            // Held until its files are gone: one asked for or made again
            // meanwhile would be opened from what is being deleted.
            let mut bases = self.bases.write().unwrap();
            // It took over since: what the other one has is nothing to it now.
            if aside && !self.is_standby() {
                return Ok(false);
            }
            if !bases.get(&name).is_some_and(|x| Arc::ptr_eq(x, &b)) {
                continue;
            }
            // Held by the map, by `b`, and by the dropping connection if it is in it.
            let users = Arc::strong_count(&b) - 2 - usize::from(Arc::ptr_eq(&b, mine));
            if users > 0 {
                return Err(Fail(1105, "HY000", format!("database {name} is in use by {users} other connection(s): it can't be dropped now")));
            }
            // A checkpoint being written would leave its file behind. No other
            // begins once no one is in it and no one can get in.
            if b.db.read().is_ok_and(|db| db.checkpoint_running()) {
                drop(bases);
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            bases.remove(&name);
            if let Some(store) = &self.store {
                // The engine lets go of its files first.
                drop(b);
                if aside { store.put_aside(&name) } else { store.remove(&name) }.map_err(|e| Fail(1105, "HY000", format!("database {name}: {e}")))?;
            }
            break;
        }
        self.note("DATABASE", &format!("{} {name}", if aside { "PUT ASIDE" } else { "DROPPED" }));
        Ok(true)
    }

    /// Commits share syncs: each waits, after letting go of the database,
    /// for a sync that covers its entry, and one sync serves all waiting.
    /// Returns whether it is on (not for a database that doesn't sync).
    pub fn group_commit(&mut self) -> bool {
        self.group_on = true;
        let mut on = false;
        for b in self.bases.get_mut().unwrap().values_mut() {
            let b = Arc::get_mut(b).expect("before serving");
            b.group = b.db.alone().ok().and_then(|mut db| db.group_commit());
            on |= b.group.is_some();
        }
        on
    }

    /// Whether a commit is answered only once the disk has it.
    fn waits_for_disk(&self) -> bool {
        self.main_base().group.as_ref().is_some_and(|g| g.waits_for_disk())
    }

    /// Syncs made by group commit so far, in the main database.
    pub fn group_syncs(&self) -> Option<u64> {
        self.main_base().group.as_ref().map(|g| g.syncs.load(Ordering::Relaxed))
    }

    /// Reload the accounts from this file whenever it changes, so rights
    /// change without a restart.
    pub fn watch_users(&mut self, file: &str) {
        self.users_file = Some(file.to_string());
        let stamp = std::fs::metadata(file).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
        *self.users_seen.lock().unwrap() = (Instant::now(), stamp);
    }

    /// The accounts as they are now. The file is looked at once a second at
    /// most; one that no longer reads is noted and the accounts kept.
    fn accounts(&self) -> Option<Arc<Users>> {
        if let Some(file) = &self.users_file {
            let mut seen = self.users_seen.lock().unwrap();
            if seen.0.elapsed() >= Duration::from_secs(1) {
                seen.0 = Instant::now();
                let stamp = std::fs::metadata(file).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
                if stamp != seen.1 {
                    seen.1 = stamp;
                    match Users::load(file) {
                        Ok(u) => {
                            self.note("ACCOUNTS", &format!("reloaded {file}: {} accounts", u.len()));
                            *self.users.write().unwrap() = Some(Arc::new(u));
                        }
                        Err(e) => self.note("ACCOUNTS", &format!("NOT reloaded, the accounts before stay: {e}")),
                    }
                }
            }
        }
        self.users.read().unwrap().clone()
    }

    /// Whether logins for this name or from this address are refused for
    /// now, after too many failures: how many seconds are left.
    fn locked_out(&self, keys: &[String]) -> Option<u64> {
        let f = self.failures.lock().unwrap();
        keys.iter()
            .filter_map(|k| f.get(k).and_then(|(_, until)| *until))
            .filter(|u| *u > Instant::now())
            .map(|u| (u - Instant::now()).as_secs() + 1)
            .max()
    }

    /// A login failed or worked: count it for its name and address.
    fn login_result(&self, keys: &[String], worked: bool) {
        let mut f = self.failures.lock().unwrap();
        for k in keys {
            if worked {
                f.remove(k);
                continue;
            }
            let e = f.entry(k.clone()).or_insert((0, None));
            e.0 += 1;
            let limit = if k.starts_with("addr:") { self.login_failures.saturating_mul(4) } else { self.login_failures };
            if e.0 >= limit {
                e.1 = Some(Instant::now() + self.login_lock);
            }
        }
        // Keep the map small: forget what isn't refused now.
        if f.len() > 10_000 {
            f.retain(|_, (_, until)| until.is_some_and(|u| u > Instant::now()));
        }
    }

    fn note(&self, kind: &str, what: &str) {
        if let Some(file) = &self.log {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
                let _ = f.write_all(format!("{kind}\t{}\n", what.split_whitespace().collect::<Vec<_>>().join(" ")).as_bytes());
            }
        }
    }

    /// Serve one connection until it closes.
    pub fn serve(&self, s: TcpStream) -> io::Result<()> {
        let Some((mut sess, mut wire, _held)) = self.greet(s)? else { return Ok(()) };
        let result = sess.run(&mut wire);
        sess.close();
        result
    }

    /// A new connection, from its first byte to its login. None if it was
    /// refused, and told why.
    #[allow(clippy::type_complexity)]
    fn greet(&self, mut s: TcpStream) -> io::Result<Option<(Session<'_>, Wire, Held<'_>)>> {
        s.set_nodelay(true)?;
        let addr = s.peer_addr().map_or_else(|_| "unknown".to_string(), |a| a.ip().to_string());
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let mut scramble = [0u8; 20];
        aws_lc_rs::rand::fill(&mut scramble).map_err(|_| io::Error::other("no random bytes"))?;
        for b in scramble.iter_mut() {
            *b = 1 + (*b % 126); // no zero bytes and nothing past 127
        }
        let mut hello = vec![10u8];
        hello.extend(VERSION.as_bytes());
        hello.push(0);
        hello.extend(id.to_le_bytes());
        hello.extend(&scramble[..8]);
        hello.push(0);
        // Long password, found rows, long flag, connect with db, protocol 41,
        // transactions, secure connection, multi results, plugin auth, no EOF
        // packets for who asks, and SSL if on offer.
        let caps: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x200 | 0x2000 | 0x8000 | 0x20000 | 0x80000 | 0x200000 | NO_EOF | if self.tls.is_some() { 0x800 } else { 0 };
        hello.extend((caps as u16).to_le_bytes());
        hello.push(45);
        hello.extend(AUTOCOMMIT.to_le_bytes());
        hello.extend(((caps >> 16) as u16).to_le_bytes());
        hello.push(21);
        hello.extend([0u8; 10]);
        hello.extend(&scramble[8..]);
        hello.push(0);
        hello.extend(b"caching_sha2_password\0");
        let mut out = Vec::new();
        packet(&mut out, &mut 0, &hello);
        s.write_all(&out)?;
        let (seq, login) = read_packet(&mut s)?;
        let asks = login.len() >= 4 && u32::from_le_bytes([login[0], login[1], login[2], login[3]]) & 0x800 != 0 && login.len() <= 36;
        match &self.tls {
            Some(tls) if asks => {
                let conn = rustls::ServerConnection::new(Arc::clone(&tls.config)).map_err(io::Error::other)?;
                let mut s = rustls::StreamOwned::new(conn, s);
                while s.conn.is_handshaking() {
                    if let Err(e) = s.conn.complete_io(&mut s.sock) {
                        self.note("TLS", &format!("REFUSED {e}"));
                        return Err(e);
                    }
                }
                let group = s.conn.negotiated_key_exchange_group().map_or("none".to_string(), |g| format!("{:?}", g.name()));
                let suite = s.conn.negotiated_cipher_suite().map_or("none".to_string(), |c| format!("{:?}", c.suite()));
                self.note("TLS", &format!("{:?} {group} {suite}", s.conn.protocol_version().expect("a version")));
                let (seq, login) = read_packet(&mut s)?;
                let mut s = Wire::Tls(Box::new(s));
                Ok(self.login(&mut s, seq, login, true, id, &addr, &scramble)?.map(|(a, h)| (a, s, h)))
            }
            Some(tls) if tls.required => {
                let mut out = Vec::new();
                packet(&mut out, &mut seq.wrapping_add(1), &err(1105, "HY000", "this server takes encrypted connections only"));
                self.note("TLS", "REFUSED a client that didn't ask for encryption");
                s.write_all(&out).map(|()| None)
            }
            _ => {
                let mut s = Wire::Plain(s);
                Ok(self.login(&mut s, seq, login, false, id, &addr, &scramble)?.map(|(a, h)| (a, s, h)))
            }
        }
    }

    fn login(&self, s: &mut Wire, seq: u8, login: Vec<u8>, encrypted: bool, conn_id: u32, addr: &str, scramble: &[u8; 20]) -> io::Result<Option<(Session<'_>, Held<'_>)>> {
        // caps(4) max(4) charset(1) filler(23) user\0 then the password proof, length first.
        let caps = login.get(..4).map_or(0, |c| u32::from_le_bytes(c.try_into().unwrap()));
        let user_end = login.iter().skip(32).position(|b| *b == 0).map_or(login.len(), |i| 32 + i);
        let user = String::from_utf8_lossy(login.get(32..user_end).unwrap_or(&[])).to_string();
        let (proof_len, proof_at) = if caps & 0x200000 != 0 {
            read_lenenc(login.get(user_end + 1..).unwrap_or(&[])).map_or((0, user_end + 2), |(n, k)| (n as usize, user_end + 1 + k))
        } else {
            (login.get(user_end + 1).copied().unwrap_or(0) as usize, user_end + 2)
        };
        let mut out = Vec::new();
        let mut seq = seq.wrapping_add(1);
        let denied = |why: &str| err(1045, "28000", &format!("Access denied for user '{user}': {why}"));
        let mut rights = Arc::new(Rights::all());
        let empty = proof_len == 0 || (proof_len == 1 && login.get(proof_at) == Some(&0));
        let mut at = proof_at + proof_len;
        if caps & 0x8 != 0 {
            at += login.get(at..).and_then(|r| r.iter().position(|b| *b == 0)).map_or(0, |i| i + 1);
        }
        let method = login.get(at..).map(|r| String::from_utf8_lossy(&r[..r.iter().position(|b| *b == 0).unwrap_or(r.len())]).to_string()).unwrap_or_default();
        let accounts = self.accounts();
        match &accounts {
            None => {
                if !empty && method == LOGIN_METHOD {
                    // No accounts: a password isn't checked. Say "fine" the way this login method expects.
                    packet(&mut out, &mut seq, &[1, 3]);
                }
            }
            Some(users) => {
                let refuse = |why: &str| {
                    self.note("LOGIN", &format!("REFUSED {user}: {why}"));
                    why.to_string()
                };
                let keys = [format!("name:{user}"), format!("addr:{addr}")];
                let why = if let Some(secs) = self.locked_out(&keys) {
                    // Refused before the password is looked at: the same for
                    // names with and without an account.
                    Some(refuse(&format!("too many failed logins: try again in {secs} s")))
                } else if !encrypted {
                    Some(refuse("logins need an encrypted connection"))
                } else if method != LOGIN_METHOD && caps & 0x80000 == 0 {
                    Some(refuse(&format!("log in with {LOGIN_METHOD}, not {method:?}")))
                } else if empty && method == LOGIN_METHOD {
                    Some(refuse("no password given"))
                } else {
                    // A client may begin with another method, as MariaDB's
                    // drivers do: it is asked to go on with this one.
                    if method != LOGIN_METHOD {
                        let mut ask = vec![0xfe];
                        ask.extend(LOGIN_METHOD.as_bytes());
                        ask.push(0);
                        ask.extend(scramble);
                        ask.push(0);
                        packet(&mut out, &mut seq, &ask);
                        s.write_all(&out)?;
                        out.clear();
                        // Its proof isn't looked at: the password itself comes next.
                        let (n, _) = read_packet(s)?;
                        seq = n.wrapping_add(1);
                    }
                    // caching_sha2_password's full authentication: the client
                    // sends the password itself, only because the connection is encrypted.
                    packet(&mut out, &mut seq, &[1, 4]);
                    s.write_all(&out)?;
                    out.clear();
                    let (n, body) = read_packet(s)?;
                    seq = n.wrapping_add(1);
                    let password = body.strip_suffix(&[0]).unwrap_or(&body);
                    if let Some(r) = users.check(&user, password) {
                        self.login_result(&keys, true);
                        self.note("LOGIN", &format!("OK {user} {}", r.text()));
                        rights = r;
                        None
                    } else {
                        self.login_result(&keys, false);
                        Some(refuse("wrong name or password"))
                    }
                };
                if let Some(why) = why {
                    packet(&mut out, &mut seq, &denied(&why));
                    return s.write_all(&out).map(|()| None);
                }
            }
        }
        // The database the client named at login (CLIENT_CONNECT_WITH_DB), if any.
        let named = (caps & 0x8 != 0)
            .then(|| login.get(proof_at + proof_len..))
            .flatten()
            .map(|r| String::from_utf8_lossy(&r[..r.iter().position(|b| *b == 0).unwrap_or(r.len())]).to_string())
            .filter(|n| !n.is_empty());
        // An account kept to one database lands there, whatever it named; the
        // database is made at its first login. Naming another is refused.
        let base = match self.landing(&rights, &user, named.as_deref()) {
            Ok(b) => b,
            Err(Fail(code, state, m)) => {
                packet(&mut out, &mut seq, &err(code, state, &m));
                return s.write_all(&out).map(|()| None);
            }
        };
        // One account's connections, and everyone's, are counted while they last.
        let held = match self.admit(&user) {
            Ok(h) => h,
            Err(Fail(code, state, m)) => {
                self.note("LOGIN", &format!("REFUSED {user}: {m}"));
                packet(&mut out, &mut seq, &err(code, state, &m));
                return s.write_all(&out).map(|()| None);
            }
        };
        packet(&mut out, &mut seq, &ok(0, 0, AUTOCOMMIT));
        s.write_all(&out)?;

        let sess = Session { handed: Default::default(), server: self, base, rights, user, conn_id, autocommit: true, open: false, begun: false, last_id: 0, found_rows: caps & 0x2 != 0, no_eof: caps & NO_EOF != 0, stmts: HashMap::new(), next_stmt: 1, vars: HashMap::new(), sending: Default::default() };
        Ok(Some((sess, held)))
    }
}

impl Base {
    pub fn new(name: &str, mut db: Db, group_commit: bool) -> Base {
        let held = limits::Held::new(db.usage().1);
        let group = if group_commit { db.group_commit() } else { None };
        db.set_name(name);
        let db = Arc::new(crate::turns::Turns::new(db));
        // An automatic checkpoint is written by a thread of its own, while
        // statements go on.
        let to = Arc::downgrade(&db);
        db.alone().expect("new").write_checkpoints_by(move |mut job| {
            let Some(db) = to.upgrade() else { return };
            std::thread::spawn(move || {
                job.write();
                let done = db.alone().map(|mut db| db.finish_checkpoint(&mut job));
                if let Ok(Err(e)) = done {
                    eprintln!("beenga: an automatic checkpoint failed, and will be tried again: {e}");
                }
                // What was put aside is let go of here, with nobody waiting.
            });
        });
        Base { name: name.to_string(), db, line: Default::default(), reads: AtomicU32::new(WRITES_ABOUT), turns: Default::default(), group, held, gone: Default::default() }
    }

    /// How far the log is written, before a statement runs under the lock.
    fn written(&self) -> Option<u64> {
        self.group.as_ref().map(|g| g.written())
    }

    /// After the lock is let go: if the statement wrote to the log, wait
    /// until that is on disk, before the client is told it is done.
    fn settle(&self, before: Option<u64>) -> Result<(), Fail> {
        let (Some(g), Some(before)) = (&self.group, before) else { return Ok(()) };
        let upto = g.written();
        if upto > before && !g.leave(upto) && !owed(&self.group, upto) {
            g.wait(upto).map_err(|e| Fail(1105, "HY000", format!("the change is made but may not be on disk: {e}. Restart the server")))?;
        }
        Ok(())
    }

    /// The database to itself, for one statement. It is never kept longer.
    fn lock(&self) -> Result<crate::turns::Alone<'_, Db>, Fail> {
        self.db.alone().map_err(|_| stopped())
    }

    /// A statement ran that may have ended a transaction: those waiting try again.
    fn woke(&self) {
        if self.turns.waiting.load(Ordering::SeqCst) > 0 {
            if let Ok(mut t) = self.turns.turn.lock() {
                *t += 1;
            }
            self.turns.wake.notify_all();
        }
    }

    /// Run a statement for a connection, waiting up to `lock_wait` while
    /// it needs what another connection's transaction holds. The account's
    /// rights are checked first, under the same lock (what a change reaches
    /// depends on the tables there are). `begin`: a transaction is opened
    /// first, in the same turn, and is open whatever comes of the statement.
    #[allow(clippy::too_many_arguments)]
    fn run_waiting(&self, lock_wait: Duration, how: How, conn: Conn, stmt: Stmt, fill: Option<Arc<sql::Fill>>, locking: bool, begin: bool, rights: &Arc<Rights>) -> Result<Output, Fail> {
        if matches!(stmt, Stmt::Checkpoint) {
            return self.checkpoint(lock_wait, conn, &stmt, rights);
        }
        let start = Instant::now();
        // A plain read shares the database with other reads. One that needs
        // what an open transaction holds goes on below, where it can wait.
        if !locking && matches!(stmt, Stmt::Select(_)) {
            if let Some(r) = self.read_beside(conn, &stmt, fill.as_deref(), rights)? {
                return Ok(r);
            }
            let db = line::soon(|| self.db.try_read()).unwrap_or_else(|| self.db.read()).map_err(|_| stopped())?;
            allowed(&db, rights, &stmt)?;
            // One that can takes what it needs and lets the database go.
            if let Some(g) = db.gather(conn, &stmt, fill.as_deref()) {
                drop(db);
                return g.finish().map_err(Fail::from);
            }
            match db.read_brief(conn, &stmt, fill.as_deref(), SLICE) {
                crate::db::Brief::Done(r) => return r.map_err(Fail::from),
                crate::db::Brief::Held => {}
                // Longer than writes should wait: run beside them.
                crate::db::Brief::Long => {
                    drop(db);
                    let from = Instant::now();
                    let report = loop {
                        let mut db = self.lock()?;
                        let r = db.report(conn, &stmt, fill.as_deref());
                        // The report waits for a checkpoint, rather than all who write for the report.
                        if r.is_some() || !db.report_later() || from.elapsed() >= REPORT_WAIT.min(db.time_limit().unwrap_or(REPORT_WAIT)) {
                            break r;
                        }
                        drop(db);
                        std::thread::sleep(Duration::from_millis(2));
                    };
                    if let Some(report) = report {
                        let _fold = Folding(self);
                        if let Some(r) = report.finish() {
                            return r.map_err(Fail::from);
                        }
                    }
                    let db = self.db.read().map_err(|_| stopped())?;
                    if let Some(r) = db.read_kept(conn, &stmt, fill.as_deref()) {
                        return r.map_err(Fail::from);
                    }
                }
            }
        }
        if !begin && !locking {
            if let Some(r) = self.batch(how, conn, &stmt, rights)? {
                return Ok(r);
            }
        }
        let ask = Asked { lock_wait, how, conn, fill, locking, rights: Arc::clone(rights), start };
        let begin = match self.beside(&ask, &stmt, begin)? {
            Beside::Came(step) => return self.came(&ask, ask.fill.is_none().then_some(stmt), step),
            Beside::Not { begin } => begin,
        };
        let (short, copy, job) = self.put(&ask, stmt, begin);
        let step = self.line.run(&self.db, job, short, Step::upto, &|upto| self.write(upto)).ok_or_else(stopped)?;
        self.came(&ask, copy, step)
    }

    /// An INSERT of many plain rows: made ready while others have the
    /// database, which it then has alone only to put them in. None: nothing
    /// was changed, and it is to be run as others are.
    fn batch(&self, how: How, conn: Conn, stmt: &Stmt, rights: &Rights) -> Result<Option<Output>, Fail> {
        // The smaller ones are run with others' (`quick`).
        if !matches!(stmt, Stmt::Insert { source: sql::InsertSource::Values(rows), .. } if rows.len() > 16) {
            return Ok(None);
        }
        let of = {
            let db = line::soon(|| self.db.try_read()).unwrap_or_else(|| self.db.read()).map_err(|_| stopped())?;
            allowed(&db, rights, stmt)?;
            db.batch_for(conn, stmt)
        };
        let Some(b) = of.and_then(|b| b.make(stmt, !how.keeps_zero)) else { return Ok(None) };
        let group = self.group.clone();
        let job = Box::new(move |db: &mut Db| {
            let written = || group.as_ref().map_or(0, |g| g.written());
            let before = written();
            // No error of its own is numbered 0: it stands for None.
            let r = db.put_batch(conn, b).map_or(Err(Fail(0, "", String::new())), |r| r.map_err(Fail::from));
            let after = written();
            Step::Ran { r, upto: if after > before { after } else { 0 }, ended: false, _litter: None }
        });
        let step = self.line.run(&self.db, job, false, Step::upto, &|upto| self.write(upto)).ok_or_else(stopped)?;
        let ask = Asked { lock_wait: Duration::ZERO, how, conn, fill: None, locking: false, rights: Arc::new(rights.clone()), start: Instant::now() };
        match self.came(&ask, None, step) {
            Err(Fail(0, ..)) => Ok(None),
            r => r.map(Some),
        }
    }

    /// A read by id goes in beside small writes while there are any, so that
    /// neither waits for the other. None: read it as other reads are. With no
    /// writes about, reads together have less to share.
    fn read_beside(&self, conn: Conn, stmt: &Stmt, fill: Option<&sql::Fill>, rights: &Rights) -> Result<Option<Output>, Fail> {
        let Some(f) = fill else { return Ok(None) };
        let n = self.reads.load(Ordering::Relaxed);
        if n >= WRITES_ABOUT {
            return Ok(None);
        }
        self.reads.store(n + 1, Ordering::Relaxed);
        if !f.shape.worth_a_try() {
            return Ok(None);
        }
        let got = {
            let db = match self.db.try_beside() {
                Some(db) => db,
                // Reads have it, and one more may join them.
                None if self.db.try_read().is_some() => return Ok(None),
                None => line::soon(|| self.db.try_beside()).unwrap_or_else(|| self.db.beside()),
            }
            .map_err(|_| stopped())?;
            allowed(&db, rights, stmt)?;
            db.small_read(conn, stmt, f)
        };
        if got.is_some() || !Db::was_busy() {
            f.shape.was_small(got.is_some());
        }
        got.map(|g| g.finish(f).map_err(Fail::from)).transpose()
    }

    /// Run it beside other small writes, if it is one. If not, it
    /// is still to be run, by one who has the database alone.
    fn beside(&self, ask: &Asked, stmt: &Stmt, begin: bool) -> Result<Beside, Fail> {
        let shape = ask.fill.as_deref().map(|f| &f.shape);
        // Those who write share a write of the log, and do best on fewer crews.
        turn();
        if self.reads.load(Ordering::Relaxed) != 0 {
            self.reads.store(0, Ordering::Relaxed);
        }
        if !Db::maybe_small(stmt) || shape.is_some_and(|s| !s.worth_a_try()) {
            return Ok(Beside::Not { begin });
        }
        let ran = |r: Result<Output, Fail>, upto, ended| Ok(Beside::Came(Step::Ran { r, upto, ended, _litter: None }));
        let (r, upto, ended, look) = {
            let db = line::soon(|| self.db.try_small()).unwrap_or_else(|| self.db.small()).map_err(|_| stopped())?;
            // What an earlier statement of this thread queued is not this one's.
            crate::log::queued();
            let ends = db.ends();
            let zero = !ask.how.keeps_zero;
            if begin {
                // Before anything can refuse the statement, as in `job`.
                match db.small_for(ask.conn, &Stmt::Begin, None, false, zero) {
                    Some(r) => r.map_err(Fail::from)?,
                    None => return Ok(Beside::Not { begin }),
                };
            }
            if let Err(f) = allowed(&db, &ask.rights, stmt) {
                return ran(Err(f), 0, false);
            }
            let mut r = db.small_for(ask.conn, stmt, ask.fill.as_deref(), false, zero);
            if r.is_none() && Db::was_busy() {
                // Counted among those who wait before it is looked again
                // whether it must: whoever ends after that wakes it.
                self.turns.waiting.fetch_add(1, Ordering::SeqCst);
                let seen = self.turns.turn.lock().map_or(0, |t| *t);
                match db.small_for(ask.conn, stmt, ask.fill.as_deref(), true, zero) {
                    Some(Err(Error::Blocked(on))) => return Ok(Beside::Came(Step::Blocked { on, seen })),
                    again => r = again,
                }
                self.turns.waiting.fetch_sub(1, Ordering::SeqCst);
            }
            let Some(r) = r else {
                shape.filter(|_| !Db::was_busy()).inspect(|s| s.was_small(false));
                return Ok(Beside::Not { begin: false });
            };
            // Others write meanwhile, and what they wrote is theirs to wait
            // for: a change in an open transaction waits for no disk. Others
            // end theirs too: then someone is woken early.
            let upto = if self.group.is_some() { crate::log::queued() } else { 0 };
            (r, upto, db.ends() != ends, db.look_due())
        };
        shape.inspect(|s| s.was_small(true));
        if look {
            self.lock()?.look();
        }
        ran(r.map_err(Fail::from), upto, ended)
    }

    /// The log written for whoever's jobs were run with one's own.
    fn write(&self, upto: u64) {
        // Each connection asks for its own again, and hears then if this failed.
        if let (Some(g), true) = (&self.group, upto > 0 && !in_crew()) {
            let _ = g.wait(upto);
        }
    }

    /// One try at what is asked: whether it is quick, the statement to run it
    /// again if it has to wait (none if it can be read again from its shape),
    /// and the job.
    fn put(&self, ask: &Asked, stmt: Stmt, begin: bool) -> (bool, Option<Stmt>, line::Job<Db, Step>) {
        let short = quick(&stmt, ask.fill.as_deref());
        let copy = ask.fill.is_none().then(|| stmt.clone());
        (short, copy, self.job(ask.how, ask.conn, stmt, ask.fill.clone(), ask.locking, begin, Arc::clone(&ask.rights)))
    }

    /// Go on from what came of the first try at a statement: to its result,
    /// or to wait for whoever has what it needs, and to try again.
    fn came(&self, ask: &Asked, mut copy: Option<Stmt>, mut step: Step) -> Result<Output, Fail> {
        let Asked { lock_wait, conn, ref fill, start, .. } = *ask;
        loop {
            match step {
                Step::Blocked { on, seen } => {
                    let stmt = match (copy, fill) {
                        (Some(s), _) => s,
                        (None, Some(f)) => sql::bind(&f.shape.stmt, &f.values).map_err(|m| Fail(1064, "42000", m))?,
                        (None, None) => unreachable!("no fill, so there is a copy"),
                    };
                    let waited = start.elapsed();
                    blocking();
                    if waited < lock_wait {
                        if let Ok(mut t) = self.turns.turn.lock() {
                            while *t == seen {
                                let Some(left) = lock_wait.checked_sub(start.elapsed()).filter(|l| !l.is_zero()) else { break };
                                match self.turns.wake.wait_timeout(t, left) {
                                    Ok(r) => t = r.0,
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                    self.turns.waiting.fetch_sub(1, Ordering::SeqCst);
                    if waited >= lock_wait {
                        self.lock()?.stop_waiting(conn);
                        self.woke();
                        let who: Vec<String> = on.iter().map(|c| c.to_string()).collect();
                        return Err(Fail(1205, "HY000", format!("Lock wait timeout exceeded; try restarting transaction (connection {} has it)", who.join(", "))));
                    }
                    if let Beside::Came(again) = self.beside(ask, &stmt, false)? {
                        copy = ask.fill.is_none().then_some(stmt);
                        step = again;
                        continue;
                    }
                    let (short, again, job) = self.put(ask, stmt, false);
                    copy = again;
                    step = self.line.run(&self.db, job, short, Step::upto, &|upto| self.write(upto)).ok_or_else(stopped)?;
                }
                Step::Ran { r, upto, ended, .. } => {
                    // Those waiting try again only when a transaction that held something ended.
                    if ended {
                        self.woke();
                    }
                    if let (Some(g), true) = (&self.group, upto > 0) {
                        if g.leave(upto) || owed(&self.group, upto) {
                            return r;
                        }
                        g.wait(upto).map_err(|e| Fail(1105, "HY000", format!("the change is made but may not be on disk: {e}. Restart the server")))?;
                    }
                    return r;
                }
            }
        }
    }

    /// CHECKPOINT: begun with the database to itself, written while others go on.
    fn checkpoint(&self, lock_wait: Duration, conn: Conn, stmt: &Stmt, rights: &Rights) -> Result<Output, Fail> {
        let start = Instant::now();
        loop {
            let begun = {
                let mut db = self.lock()?;
                allowed(&db, rights, stmt)?;
                let r = db.begin_checkpoint_for(conn);
                if !matches!(r, Err(Error::Blocked(_))) || start.elapsed() >= lock_wait {
                    db.stop_waiting(conn);
                }
                r
            };
            match begun {
                Ok(mut job) => {
                    job.write();
                    return Ok(self.lock()?.finish_checkpoint(&mut job)?.output());
                }
                // One being written ends by itself, however long it takes.
                Err(Error::Blocked(on)) if on.is_empty() || start.elapsed() < lock_wait => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// One try at a statement, for whoever has the database to run.
    #[allow(clippy::too_many_arguments)]
    fn job(&self, how: How, conn: Conn, stmt: Stmt, fill: Option<Arc<sql::Fill>>, locking: bool, begin: bool, rights: Arc<Rights>) -> line::Job<Db, Step> {
        let (group, turns) = (self.group.clone(), Arc::clone(&self.turns));
        Box::new(move |db: &mut Db| {
            if begin {
                // Before anything can refuse the statement: the session takes it as open.
                if let Err(e) = db.run_as(conn, Stmt::Begin, false) {
                    return Step::Ran { r: Err(e.into()), upto: 0, ended: false, _litter: None };
                }
            }
            if let Err(f) = allowed(db, &rights, &stmt) {
                return Step::Ran { r: Err(f), upto: 0, ended: false, _litter: None };
            }
            let written = || group.as_ref().map_or(0, |g| g.written());
            let (before, ends, start) = (written(), db.ends(), Instant::now());
            db.set_key_checks(how.key_checks);
            db.set_zero_is_next(!how.keeps_zero);
            let r = db.run_kept(conn, stmt, locking, fill.as_deref());
            if let Some(f) = &fill {
                f.shape.took.store(start.elapsed().as_micros().min(u32::MAX as u128 - 1) as u32, Ordering::Relaxed);
            }
            match r {
                Err(Error::Blocked(on)) => {
                    // Noted before the database is let go: whoever it waits
                    // for ends after this, and is seen.
                    turns.waiting.fetch_add(1, Ordering::SeqCst);
                    let seen = turns.turn.lock().map_or(0, |t| *t);
                    Step::Blocked { on, seen }
                }
                r => {
                    // How far this statement wrote, read before others can write.
                    let after = written();
                    Step::Ran { r: r.map_err(Fail::from), upto: if after > before { after } else { 0 }, ended: db.ends() != ends, _litter: db.litter() }
                }
            }
        })
    }

}

/// So many reads since the last write, about, and there are none to go beside.
const WRITES_ABOUT: u32 = 256;
/// How long a SELECT may hold writes up before it is run beside them.
const SLICE: Duration = Duration::from_millis(3);
/// How long a report waits for its turn before it is run with the database to itself.
const REPORT_WAIT: Duration = Duration::from_secs(5);
/// Changes put back at once after a report: others get their turn in between.
const FOLD: usize = 2_000;

/// Puts together what was put apart for a report, when dropped: whatever
/// came of the report.
struct Folding<'a>(&'a Base);

impl Drop for Folding<'_> {
    fn drop(&mut self) {
        while self.0.db.alone().is_ok_and(|mut db| db.fold(FOLD)) {
            std::thread::yield_now();
        }
    }
}

/// How a client says who it is.
const LOGIN_METHOD: &str = "caching_sha2_password";
/// `CLIENT_DEPRECATE_EOF`. Java's driver finds no rows in the results of
/// statements it prepared on a server that doesn't offer it.
const NO_EOF: u32 = 0x100_0000;

/// An error to send: MySQL error number, SQL state, message.
struct Fail(u16, &'static str, String);

fn stopped() -> Fail {
    Fail(1105, "HY000", "this database can't be used from this connection any more: connect again. If that fails too, the server met an internal error: restart it".into())
}

/// MySQL's number for a value a column doesn't take. Drivers make their own
/// kinds of errors from it, which apps catch: a NULL is an `IntegrityError`.
fn value_refused(m: &str) -> Option<(u16, &'static str)> {
    let (_, why) = m.strip_prefix("column ")?.split_once(' ')?;
    Some(match () {
        _ if why == "can't be NULL" => (1048, "23000"),
        _ if why == "needs a value" => (1364, "HY000"),
        _ if why.contains(" is out of range for ") || why.contains(" is too large for ") => (1264, "22003"),
        _ if why.starts_with("text of ") && why.contains(" characters is longer than ") => (1406, "22001"),
        _ if why.contains(" isn't a date: ") => (1292, "22007"),
        _ if why.contains(" isn't one of ") => (1265, "01000"),
        _ => return None,
    })
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        match e {
            Error::Parse(m) => Fail(1064, "42000", m),
            // MySQL's numbers for a column or a table that isn't there, which clients and ORMs look at.
            Error::Refused(m) if m.starts_with("there's no column ") || m.contains(" has no column ") => Fail(1054, "42S22", m),
            Error::Refused(m) if m.starts_with("there's no table ") => Fail(1146, "42S02", m),
            Error::Refused(m) => match value_refused(&m) {
                Some((code, state)) => Fail(code, state, m),
                None => Fail(1105, "HY000", m),
            },
            Error::Key(code, m) => Fail(code, "23000", m),
            Error::Routine(code, m) => Fail(code, if matches!(code, 1304 | 1305 | 1318 | 1327 | 1172 | 1414) { "42000" } else { "HY000" }, m),
            Error::Log(e) => Fail(1105, "HY000", format!("the database couldn't write its log: {e}")),
            e @ Error::Blocked(_) => Fail(1205, "HY000", format!("Lock wait timeout exceeded; try restarting transaction: {e}")),
            e @ Error::Deadlock => Fail(1213, "40001", e.to_string()),
            e @ Error::Stale(_) => Fail(1105, "HY000", e.to_string()),
            Error::Full(m) => Fail(1114, "HY000", m),
            e @ Error::TimedOut => Fail(3024, "HY000", e.to_string()),
        }
    }
}

struct Prepared {
    stmt: Stmt,
    params: usize,
    types: Vec<(u8, bool)>,
    locking: bool,
    /// Reads `information_schema`: runs on the catalogue, not the data.
    info: bool,
    /// Its plans, kept from one run to the next.
    own: sql::OwnShapes,
    text: Box<str>,
}

impl Prepared {
    /// The statement with these values in, and its shape if its plan may be
    /// kept for the next run.
    fn with(&self, values: Vec<Value>) -> Result<(Stmt, Option<sql::Fill>), String> {
        let stmt = sql::bind(&self.stmt, &values)?;
        // What runs on the catalogue runs on tables made for that one read.
        let kept = if self.info { None } else { self.own.fill(&[], values, &stmt, Some(&self.text), || Some(self.stmt.clone())) };
        Ok((stmt, kept))
    }
}

/// Whether a name, in lower case, is anywhere in a text, in any case.
fn has(text: &str, name: &str) -> bool {
    let first = name.as_bytes()[0];
    text.as_bytes().windows(name.len()).any(|w| w[0].to_ascii_lowercase() == first && w.eq_ignore_ascii_case(name.as_bytes()))
}

/// A statement naming `information_schema.x`, with the `information_schema.`
/// taken out; `None` if it names none.
fn info_sql(sql: &str) -> Option<String> {
    if !has(sql, "information_schema") {
        return None;
    }
    let (toks, spans) = sql::lex_spans(sql).ok()?;
    let at: Vec<usize> = (0..toks.len().saturating_sub(1))
        .filter(|&i| matches!(&toks[i], Tok::Word(w) | Tok::Quoted(w) if w == "information_schema") && toks[i + 1] == Tok::Sym("."))
        .collect();
    if at.is_empty() {
        return None;
    }
    let mut out = sql.to_string();
    for &i in at.iter().rev() {
        out.replace_range(spans[i].0..spans[i + 1].1, "");
    }
    // `x COLLATE name`, as Java's driver asks for columns: the catalogue's own
    // words are compared as they are.
    if has(&out, "collate") {
        let (toks, spans) = sql::lex_spans(&out).ok()?;
        for i in (0..toks.len().saturating_sub(1)).rev() {
            if matches!(&toks[i], Tok::Word(w) if w == "collate") && matches!(&toks[i + 1], Tok::Word(_) | Tok::Quoted(_)) {
                out.replace_range(spans[i].0..spans[i + 1].1, "");
            }
        }
    }
    Some(out)
}

/// A statement as its connection asked for it.
struct Asked {
    lock_wait: Duration,
    how: How,
    conn: Conn,
    fill: Option<Arc<sql::Fill>>,
    locking: bool,
    rights: Arc<Rights>,
    start: Instant,
}

/// A connection's statement that was sent in, and all it takes to go on with
/// it once something came of it.
struct Sent {
    base: Arc<Base>,
    ask: Asked,
    copy: Option<Stmt>,
    /// It is the end of the transaction.
    ends: bool,
    /// How its answer is sent.
    seq: u8,
    sql: String,
    binary: bool,
}

/// Whether a statement may be sent in, and the one that was.
#[derive(Default)]
struct Handed {
    /// Only for a statement that is all its message asks for: set just before
    /// it is run, and taken by it.
    may: bool,
    sent: Option<Box<Sent>>,
}

/// What a statement that was sent in gives for now. No client ever sees it.
fn later() -> Fail {
    Fail(0, "HY000", "the statement was sent in and its answer comes later".into())
}

struct Session<'a> {
    handed: Handed,
    server: &'a Server,
    /// The database in use: the main one, or the one USE named.
    base: Arc<Base>,
    rights: Arc<Rights>,
    user: String,
    conn_id: u32,
    autocommit: bool,
    /// The engine has a transaction open for this connection: from its
    /// first write (or SELECT ... FOR UPDATE) until it ends.
    open: bool,
    /// BEGIN was sent and nothing has been written yet: the engine's
    /// transaction starts at the first write, so one that only reads holds
    /// no one up, and doesn't hold back a checkpoint.
    begun: bool,
    last_id: u64,
    /// The client asked for rows matched, not rows changed, after a write.
    found_rows: bool,
    /// The client reads results without EOF packets (`CLIENT_DEPRECATE_EOF`).
    no_eof: bool,
    stmts: HashMap<u32, Prepared>,
    next_stmt: u32,
    /// The connection's @variables.
    vars: HashMap<String, Value>,
    sending: standby::Sending,
}

/// A connection as what runs a procedure's statements: each goes the way a
/// statement the client sent does, with its rights, waits and transactions.
impl crate::proc::Host for Session<'_> {
    type Err = Fail;
    fn run(&mut self, stmt: Stmt, locking: bool, kept: Option<sql::Fill>) -> Result<Output, Fail> {
        match self.statement(stmt, locking, kept.map(Arc::new))? {
            Answer::Rows { columns, rows, .. } => Ok(Output::Rows { columns, rows }),
            Answer::Done { affected, last_id, matched } => {
                if let Some(id) = last_id {
                    self.last_id = id;
                }
                Ok(Output::Done { affected, last_id, matched })
            }
            Answer::Many(_) | Answer::Bytes(_) => Err(Fail(1105, "HY000", "a procedure can't hold a statement that gives several results".into())),
        }
    }
    fn proc(&mut self, name: &str) -> Result<Option<Arc<sql::Proc>>, Fail> {
        Ok(self.base.db.read().map_err(|_| stopped())?.procedure(name))
    }
    fn var(&mut self, name: &str) -> Value {
        self.vars.get(name).cloned().unwrap_or(Value::Null)
    }
    fn set_var(&mut self, name: &str, v: Value) {
        self.vars.insert(name.to_string(), v);
    }
    fn last_id(&mut self) -> u64 {
        self.last_id
    }
    fn fail(&mut self, code: u16, msg: String) -> Fail {
        Error::Routine(code, msg).into()
    }
}

enum Answer {
    Rows { table: String, columns: Vec<OutCol>, rows: Vec<Vec<Value>> },
    Done { affected: u64, last_id: Option<u64>, matched: u64 },
    /// One column, for a standby.
    Bytes(Vec<Vec<u8>>),
    /// Several results, one after the other: ASK gives its SQL, then the rows.
    Many(Vec<Answer>),
}

/// More results follow this one (SERVER_MORE_RESULTS_EXISTS).
const MORE_RESULTS: u16 = 0x0008;
const DAY_MICROS: u64 = 86_400_000_000;

fn now_micros() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

fn text_col(name: &str) -> OutCol {
    OutCol { name: name.into(), ty: None, shown: None }
}

/// What came of the SQL a model wrote.
enum Tried {
    Ran(String, Answer),
    Refused(String),
    Waits(Stmt),
}

impl<'a> Session<'a> {
    fn status(&self) -> u16 {
        (if self.autocommit { AUTOCOMMIT } else { 0 }) | if self.open || self.begun { IN_TRANS } else { 0 }
    }

    fn conn(&self) -> Conn {
        self.conn_id as Conn
    }

    /// End the transaction, if there is one, with COMMIT or ROLLBACK.
    fn finish(&mut self, how: Stmt) -> Result<(), Fail> {
        self.finish_as(how, false)
    }

    /// `finish`; `may`: it may be sent in.
    fn finish_as(&mut self, how: Stmt, may: bool) -> Result<(), Fail> {
        self.begun = false;
        if std::mem::take(&mut self.open) {
            let r = self.ask_for(how, None, false, false, true, may);
            self.finished(&r);
            r?;
        }
        Ok(())
    }

    fn finished(&mut self, r: &Result<Output, Fail>) {
        // A COMMIT that waited too long (its additions are to a row
        // another has) leaves the transaction open, to commit again or
        // roll back; and to be rolled back if the connection goes.
        self.open = matches!(r, Err(Fail(1205, ..)));
    }

    /// Run a statement on this connection's database. `may`: a quick one may be sent in and
    /// gone on with later (`resume`). The answer is then `later`, and this
    /// connection does nothing until it has come.
    fn ask_for(&mut self, stmt: Stmt, fill: Option<Arc<sql::Fill>>, locking: bool, begin: bool, ends: bool, may: bool) -> Result<Output, Fail> {
        let (wait, how, conn) = (self.server.lock_wait, self.server.how(self.conn_id), self.conn());
        if !may || !quick(&stmt, fill.as_deref()) || !sends() {
            return self.base.run_waiting(wait, how, conn, stmt, fill, locking, begin, &self.rights);
        }
        let ask = Asked { lock_wait: wait, how, conn, fill, locking, rights: Arc::clone(&self.rights), start: Instant::now() };
        let begin = match self.base.beside(&ask, &stmt, begin)? {
            Beside::Came(step) => return self.base.came(&ask, ask.fill.is_none().then_some(stmt), step),
            Beside::Not { begin } => begin,
        };
        let to = sender().expect("asked just now");
        let (_, copy, job) = self.base.put(&ask, stmt, begin);
        if let Some(job) = self.base.line.send(job, to) {
            let step = self.base.line.lead(&self.base.db, job, Step::upto, &|upto| self.base.write(upto)).ok_or_else(stopped)?;
            return self.base.came(&ask, copy, step);
        }
        self.handed.sent = Some(Box::new(Sent { base: Arc::clone(&self.base), ask, copy, ends, seq: 0, sql: String::new(), binary: false }));
        Err(later())
    }

    /// Whether a statement was sent in, and its answer is still to come.
    fn away(&self) -> bool {
        self.handed.sent.is_some()
    }

    /// Something came of the statement that was sent in: end it, and add its
    /// answer to `out`.
    fn resume(&mut self, at: line::At<Db, Step>, out: &mut Vec<u8>) {
        let Some(s) = self.handed.sent.take() else { return };
        let Sent { base, ask, copy, ends, mut seq, sql, binary } = *s;
        let step = match at {
            line::At::Ran(step) => Some(step),
            line::At::Lead(job) => base.line.lead(&base.db, job, Step::upto, &|upto| base.write(upto)),
            line::At::Gone | line::At::InLine => None,
        };
        let r = step.ok_or_else(stopped).and_then(|step| base.came(&ask, copy, step));
        let answer = if ends {
            self.finished(&r);
            r.map(|_| Answer::Done { affected: 0, last_id: None, matched: 0 })
        } else {
            self.ran(r, String::new())
        };
        self.send(out, &mut seq, &sql, answer, binary);
    }

    /// A transaction open when the connection goes is rolled back.
    fn end(&mut self) {
        let _ = self.finish(Stmt::Rollback);
    }

    /// The connection is gone: nothing of it stays.
    fn close(&mut self) {
        self.server.sent.lock().unwrap().remove(&self.conn_id);
        self.end();
        self.server.set_key_checks(self.conn_id, true);
        self.server.set_keeps_zero(self.conn_id, false);
    }

    fn run(&mut self, s: &mut (impl Read + Write)) -> io::Result<()> {
        // A message is a head and a body: read ahead, they take one call and not two.
        let mut ahead = io::BufReader::with_capacity(READ_AHEAD, s);
        loop {
            let (_, body) = read_packet(&mut ahead)?;
            let mut out = Vec::new();
            let on = self.answer(&body, &mut out);
            if !out.is_empty() {
                ahead.get_mut().write_all(&out)?;
            }
            if !on {
                return Ok(());
            }
        }
    }

    /// The answer to one message, added to `out`. False if it is the
    /// connection's last.
    fn answer(&mut self, body: &[u8], out: &mut Vec<u8>) -> bool {
        let mut seq = 1u8;
        if !matches!(body.first(), Some(1) | None) {
            if self.base.gone.load(Ordering::SeqCst) {
                packet(out, &mut seq, &err(1053, "08S01", &format!("{} was put back from a backup: connect again", self.base.name)));
                return false;
            }
            // Rights as the accounts file says now; an account taken away ends its connections.
            if let Some(users) = self.server.accounts() {
                match users.rights_of(&self.user) {
                    // An account moved to another database, or newly kept to one,
                    // while it's connected somewhere else: the connection ends.
                    Some(r) if r.home.as_ref().is_some_and(|h| *h != self.base.name) => {
                        self.server.note("LOGIN", &format!("ENDED {}: the account is kept to another database now", self.user));
                        packet(out, &mut seq, &err(1044, "42000", &format!("Access denied for user '{}': the account is kept to another database now", self.user)));
                        return false;
                    }
                    Some(r) => self.rights = r,
                    None => {
                        self.server.note("LOGIN", &format!("ENDED {}: the account was removed", self.user));
                        packet(out, &mut seq, &err(1045, "28000", &format!("Access denied for user '{}': the account was removed", self.user)));
                        return false;
                    }
                }
            }
        }
        match body.first() {
            Some(1) | None => return false,
            Some(3) => {
                let sql = String::from_utf8_lossy(&body[1..]).to_string();
                let answer = self.query(&sql);
                if let Some(s) = &mut self.handed.sent {
                    (s.seq, s.sql) = (seq, sql);
                    return true;
                }
                self.send(out, &mut seq, &sql, answer, false);
            }
            Some(0x16) => {
                let full = String::from_utf8_lossy(&body[1..]).to_string();
                let full = match self.local_names(&full) {
                    Ok(f) => f.into_owned(),
                    Err(_) => full.clone(),
                };
                let info = info_sql(&full);
                let full = info.clone().unwrap_or(full);
                let (sql, locking) = sql::strip_locking(&full);
                match sql::parse_prepared(&sql) {
                    Ok((stmt, params)) => {
                        let id = self.next_stmt;
                        self.next_stmt += 1;
                        let mut b = vec![0];
                        b.extend(id.to_le_bytes());
                        // What it will give, so a client knows a query from a change.
                        let columns = match &stmt {
                            Stmt::Select(q) if info.is_none() => self.columns_of(q, &stmt, params),
                            _ => Vec::new(),
                        };
                        b.extend((columns.len() as u16).to_le_bytes());
                        b.extend((params as u16).to_le_bytes());
                        b.extend([0, 0, 0]);
                        packet(out, &mut seq, &b);
                        if params > 0 {
                            for i in 0..params {
                                let ct = ColType { code: T_VAR_STRING, unsigned: false, decimals: 0, length: 0, text: true };
                                column_def(out, &mut seq, "", &format!("?{i}"), &ct, false, false);
                            }
                            if !self.no_eof {
                                packet(out, &mut seq, &eof(self.status()));
                            }
                        }
                        if !columns.is_empty() {
                            for (name, _, ct, primary) in &shape(&columns, &[], true).cols {
                                column_def(out, &mut seq, "", name, ct, *primary, *primary);
                            }
                            if !self.no_eof {
                                packet(out, &mut seq, &eof(self.status()));
                            }
                        }
                        self.stmts.insert(id, Prepared { stmt, params, types: Vec::new(), locking, info: info.is_some(), own: Default::default(), text: (*sql).into() });
                    }
                    Err(m) => packet(out, &mut seq, &err(1064, "42000", &m)),
                }
            }
            Some(0x17) => {
                let id = body.get(1..5).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
                let answer = match self.stmts.get_mut(&id) {
                    None => Err(Fail(1243, "HY000", format!("unknown prepared statement {id}"))),
                    Some(p) => match read_params(body.get(10..).unwrap_or(&[]), p.params, &mut p.types) {
                        Err(m) => Err(Fail(1210, "HY000", m)),
                        Ok(values) => match p.with(values) {
                            Err(m) => Err(Fail(1210, "HY000", m)),
                            Ok((stmt, kept)) => Ok((stmt, p.locking, p.info, kept)),
                        },
                    },
                };
                let answer = answer.and_then(|(stmt, locking, info, kept)| {
                    if info {
                        return self.run_info(stmt);
                    }
                    self.handed.may = true;
                    self.statement(stmt, locking, kept.map(Arc::new))
                });
                if let Some(s) = &mut self.handed.sent {
                    (s.seq, s.sql, s.binary) = (seq, "(prepared)".into(), true);
                    return true;
                }
                self.send(out, &mut seq, "(prepared)", answer, true);
            }
            Some(0x19) => {
                // Close a prepared statement: no answer is sent.
                if let Some(b) = body.get(1..5) {
                    self.stmts.remove(&u32::from_le_bytes(b.try_into().unwrap()));
                }
            }
            Some(0x1a) => packet(out, &mut seq, &ok(0, 0, self.status())),
            Some(0x1f) => {
                self.end();
                self.autocommit = true;
                self.stmts.clear();
                packet(out, &mut seq, &ok(0, 0, self.status()));
            }
            Some(2) => {
                let name = String::from_utf8_lossy(&body[1..]).to_string();
                match self.use_base(&name) {
                    Ok(()) => packet(out, &mut seq, &ok(0, 0, self.status())),
                    Err(Fail(code, state, m)) => packet(out, &mut seq, &err(code, state, &m)),
                }
            }
            Some(0x0e) => packet(out, &mut seq, &ok(0, 0, self.status())),
            Some(4) => packet(out, &mut seq, &ending(self.status(), self.no_eof)),
            Some(other) => packet(out, &mut seq, &err(1047, "08S01", &format!("command {other} isn't supported"))),
        }
        true
    }

    /// The columns a prepared SELECT will give. None are said, which a client
    /// may read as a change, for one this account may not run or that can't be planned
    /// before its values are known: running it then says what is wrong.
    fn columns_of(&self, q: &sql::Query, stmt: &Stmt, params: usize) -> Vec<OutCol> {
        let Ok(db) = self.base.db.read() else { return Vec::new() };
        match allowed(&db, &self.rights, stmt) {
            Ok(()) => db.columns_of(q, params).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    fn send(&mut self, out: &mut Vec<u8>, seq: &mut u8, sql: &str, answer: Result<Answer, Fail>, binary: bool) {
        self.send_one(out, seq, sql, answer, binary, 0)
    }

    fn send_one(&mut self, out: &mut Vec<u8>, seq: &mut u8, sql: &str, answer: Result<Answer, Fail>, binary: bool, more: u16) {
        match answer {
            Ok(Answer::Many(list)) => {
                let n = list.len();
                for (i, a) in list.into_iter().enumerate() {
                    self.send_one(out, seq, sql, Ok(a), binary, if i + 1 < n { MORE_RESULTS } else { more });
                }
            }
            Ok(Answer::Rows { table, columns, rows }) => {
                self.server.note("ROWS", &format!("{}\t{sql}", rows.len()));
                result_set(out, seq, &table, &columns, &rows, self.status() | more, binary, self.no_eof);
            }
            Ok(Answer::Bytes(rows)) => {
                packet(out, seq, &[1]);
                let ct = ColType { code: T_VAR_STRING, unsigned: false, decimals: 0, length: u32::MAX, text: false };
                column_def(out, seq, "", "Sent", &ct, true, false);
                if !self.no_eof {
                    packet(out, seq, &eof(self.status() | more));
                }
                for r in &rows {
                    let mut b = Vec::with_capacity(r.len() + 9);
                    lenbytes(&mut b, r);
                    packet(out, seq, &b);
                }
                packet(out, seq, &ending(self.status() | more, self.no_eof));
            }
            Ok(Answer::Done { affected, last_id, matched }) => {
                // A client that asked for found rows (CLIENT_FOUND_ROWS) gets
                // rows matched; others, rows changed, as from MySQL.
                let n = if self.found_rows { matched } else { affected };
                self.server.note("DONE", &format!("{n}\t{sql}"));
                if let Some(id) = last_id {
                    self.last_id = id;
                }
                packet(out, seq, &ok(n, last_id.unwrap_or(0), self.status() | more));
            }
            Err(Fail(code, state, m)) => {
                self.server.note("REFUSED", &format!("{m}\t{sql}"));
                packet(out, seq, &err(code, state, &m));
            }
        }
    }

    /// `db.table`, with `db` this connection's database, as ORMs write it:
    /// the `db.` is taken out so the engine sees the table alone. Only where
    /// a table of that name follows, so `t.column` is left as it is.
    fn local_names<'q>(&mut self, sql: &'q str) -> Result<Cow<'q, str>, Fail> {
        // Most name no database: seen without splitting them into words.
        if !sql.contains('.') || !has(sql, &self.base.name) {
            return Ok(Cow::Borrowed(sql));
        }
        let Ok((toks, spans)) = sql::lex_spans(sql) else { return Ok(Cow::Borrowed(sql)) };
        let here = self.base.name.clone();
        let named = |t: &Tok| match t {
            Tok::Word(w) | Tok::Quoted(w) => Some(w.to_lowercase()),
            _ => None,
        };
        let at: Vec<usize> = (0..toks.len().saturating_sub(2))
            .filter(|&i| named(&toks[i]).as_deref() == Some(here.as_str()) && toks[i + 1] == Tok::Sym(".") && named(&toks[i + 2]).is_some())
            .collect();
        if at.is_empty() {
            return Ok(Cow::Borrowed(sql));
        }
        // A procedure's body is kept as text: the tables it names may come
        // later, so every `db.` of this database goes.
        let whole = matches!(toks.first(), Some(Tok::Word(w)) if w == "create") && toks.iter().take(9).any(|t| matches!(t, Tok::Word(w) if w == "procedure"));
        let tables: std::collections::HashSet<String> = if whole { Default::default() } else { self.with_db(|db| db.tables().map(|t| t.name.clone()).collect())? };
        let mut out = sql.to_string();
        for &i in at.iter().rev() {
            if whole || named(&toks[i + 2]).is_some_and(|t| tables.contains(&t)) {
                out.replace_range(spans[i].0..spans[i + 1].1, "");
            }
        }
        Ok(Cow::Owned(out))
    }

    /// A read of `information_schema`, on a catalogue made for it of the
    /// tables this account may read. MySQL 8 shows its columns' names in
    /// capitals unless the query gives an alias.
    fn run_info(&mut self, stmt: Stmt) -> Result<Answer, Fail> {
        let Stmt::Select(q) = &stmt else { return Err(Fail(1044, "42000", "information_schema can only be read".into())) };
        let headers = q.headers();
        let mut schemas = self.names_seen();
        schemas.insert(0, "information_schema".to_string());
        let (rights, schema) = (Arc::clone(&self.rights), self.base.name.clone());
        let mut cat = self.with_db(|db| db.information_schema(&schema, &schemas, &|t| rights.may(Access::Read, t)))??;
        // A catalogue table MySQL has and this one doesn't is an empty one with
        // the columns the query names, so COUNT(*) on it gives 0.
        let mut reads = Vec::new();
        sql::query_tables(q, &mut reads);
        reads.retain(|t| cat.table(t).is_none());
        if !reads.is_empty() {
            let mut cols = std::collections::BTreeSet::new();
            let _ = sql::map_query(q, &mut |e| {
                if let sql::Expr::Col(_, n) = e {
                    cols.insert(n.clone());
                }
                Ok(None)
            });
            cols.remove("id");
            let defs: Vec<String> = cols.iter().map(|c| format!("`{c}` TEXT")).collect();
            for t in &reads {
                // One it can't make is refused below, and answered with no rows.
                let _ = cat.execute(&format!("CREATE TABLE IF NOT EXISTS `{t}` ({})", defs.join(", ")));
            }
        }
        let star = headers.iter().any(Option::is_none) && !reads.is_empty();
        if star {
            return Ok(Answer::Rows { table: String::new(), columns: vec![text_col("nothing")], rows: vec![] });
        }
        match cat.run(stmt) {
            Ok(Output::Rows { mut columns, rows }) => {
                // Which columns an alias named: those keep the alias as written.
                let mut aliased = vec![false; columns.len()];
                let mut at = 0;
                for (inner, shown, has_alias) in headers.into_iter().flatten() {
                    if let Some(i) = (at..columns.len()).find(|&i| columns[i].name == shown || columns[i].name == inner) {
                        aliased[i] = has_alias;
                        at = i + 1;
                    }
                }
                for (c, a) in columns.iter_mut().zip(aliased) {
                    if !a && crate::db::info_column(&c.name.to_lowercase()) {
                        c.name = c.name.to_uppercase();
                    }
                }
                Ok(Answer::Rows { table: String::new(), columns, rows })
            }
            Ok(Output::Done { affected, last_id, matched }) => Ok(Answer::Done { affected, last_id, matched }),
            // A table not kept here that the query couldn't be run on: no rows,
            // so tools see "nothing there".
            Err(_) if !reads.is_empty() => Ok(Answer::Rows { table: String::new(), columns: vec![text_col("nothing")], rows: vec![] }),
            Err(e) => Err(e.into()),
        }
    }

    fn query(&mut self, full: &str) -> Result<Answer, Fail> {
        // The ends of a transaction, as they are nearly always written.
        for (text, stmt) in [("begin", Stmt::Begin), ("commit", Stmt::Commit), ("rollback", Stmt::Rollback), ("start transaction", Stmt::Begin)] {
            if full.eq_ignore_ascii_case(text) {
                self.handed.may = true;
                return self.statement(stmt, false, None);
            }
        }
        let local = self.local_names(full)?;
        let full = &*local;
        let (sql, locking) = sql::strip_locking(full);
        // A statement that differs from an earlier one only in its values is
        // read through the shape they share, and can use the plan kept for it.
        // What the checks below look at is the same for the whole shape, so
        // one that passed them needs only this. With FOR UPDATE taken off, a
        // statement may share the shape of one the server answers itself.
        let shaped = sql::shaped(sql);
        if let Some(s) = &shaped {
            if !locking && s.fill.shape.engines.load(Ordering::Relaxed) {
                let s = shaped.expect("seen just now");
                self.handed.may = true;
                return self.statement(s.stmt, false, Some(Arc::new(s.fill)));
            }
        }
        let (toks, spans) = sql::lex_spans(full).map_err(|m| Fail(1064, "42000", m))?;
        // Nothing but comments: the mysql client sends a file's comment
        // lines by themselves, and MySQL answers OK, so a dump loads.
        if toks.iter().all(|t| *t == Tok::Sym(";")) {
            // Except mysqldump's /*!40014 SET FOREIGN_KEY_CHECKS=0 */, which MySQL runs.
            if let Some(inner) = full.trim().trim_end_matches(';').trim().strip_prefix("/*!").and_then(|s| s.strip_suffix("*/")) {
                let set = sql::lex(inner.trim_start_matches(|c: char| c.is_ascii_digit())).unwrap_or_default();
                if matches!(set.first(), Some(Tok::Word(w)) if w == "set") && set.iter().any(|t| matches!(t, Tok::Word(w) if w == "foreign_key_checks" || w == "sql_mode")) {
                    self.housekeeping(&set)?;
                }
            }
            return Ok(Answer::Done { affected: 0, last_id: None, matched: 0 });
        }
        if let Some(sql) = info_sql(full) {
            let mut stmts = sql::parse(&sql).map_err(|m| Fail(1064, "42000", m))?;
            if stmts.len() != 1 {
                return Err(Fail(1064, "42000", "send one statement at a time".into()));
            }
            return self.run_info(stmts.remove(0));
        }
        // SET @a = ..., and statements that read @variables, are the engine's.
        let is_var = |t: &Tok| matches!(t, Tok::Word(w) if w.len() > 1 && w.starts_with('@') && !w.starts_with("@@"));
        let sets_var = matches!(toks.first(), Some(Tok::Word(w)) if w == "set") && toks.get(1).is_some_and(is_var) && !toks.iter().any(|t| matches!(t, Tok::Word(w) if w.starts_with("@@")));
        let routine = match toks.first() {
            Some(Tok::Word(w)) if w == "call" => true,
            Some(Tok::Word(w)) if w == "create" || w == "drop" => toks.iter().take(9).any(|t| matches!(t, Tok::Word(w) if w == "procedure")),
            Some(Tok::Word(w)) if w == "show" => toks.iter().take(3).any(|t| matches!(t, Tok::Word(w) if w == "procedure")),
            _ => false,
        };
        if !sets_var && !routine {
            if let Some(a) = self.housekeeping(&toks)? {
                return Ok(a);
            }
        }
        // LAST_INSERT_ID() beside other things is put in as a value too.
        let (assigns, vars) = (toks.contains(&Tok::Sym(":=")), toks.iter().any(|t| is_var(t) || matches!(t, Tok::Word(w) if w == "last_insert_id")));
        let (mut stmt, mut fill) = match shaped {
            Some(s) => {
                if !locking {
                    s.fill.shape.engines.store(true, Ordering::Relaxed);
                }
                (s.stmt, Some(Arc::new(s.fill)))
            }
            None => {
                // An INSERT may be long: what was split into words above isn't split again.
                let insert = matches!(toks.first(), Some(Tok::Word(w)) if w == "insert") && sql.len() == full.len();
                let mut stmts = if insert { sql::parse_lexed(full, (toks, spans)) } else { sql::parse(sql) }.map_err(|m| Fail(1064, "42000", m))?;
                if stmts.len() != 1 {
                    return Err(Fail(1064, "42000", "send one statement at a time".into()));
                }
                (stmts.remove(0), None)
            }
        };
        let plain = !matches!(stmt, Stmt::Call { .. } | Stmt::SetVars(_) | Stmt::CreateProcedure { .. });
        if plain && assigns {
            // `@v := value` inside the statement: the variables live where it runs.
            let out = crate::proc::run_live(self, None, &stmt, &[], locking)?;
            return Ok(match out {
                Output::Rows { columns, rows } => Answer::Rows { table: String::new(), columns, rows },
                Output::Done { affected, last_id, matched } => Answer::Done { affected, last_id, matched },
            });
        }
        if vars && plain {
            stmt = crate::proc::with_vars(self, &stmt).map_err(|m| Fail(1064, "42000", m))?;
            fill = None;
        }
        self.handed.may = true;
        self.statement(stmt, locking, fill)
    }

    /// USE, or the protocol's own command for it.
    fn use_base(&mut self, name: &str) -> Result<(), Fail> {
        if self.rights.home.as_ref().is_some_and(|h| *h != name.to_lowercase()) {
            return Err(Fail(1044, "42000", format!("Access denied for user '{}' to database '{name}'", self.user)));
        }
        let b = self.server.base(name)?;
        if !Arc::ptr_eq(&b, &self.base) && (self.open || self.begun) {
            // A transaction belongs to one database's engine.
            return Err(Fail(1105, "HY000", "finish the transaction before changing database".into()));
        }
        self.base = b;
        Ok(())
    }

    /// The databases this account may know of: its own, or all of them.
    fn names_seen(&self) -> Vec<String> {
        match &self.rights.home {
            Some(h) => vec![h.clone()],
            None => self.server.base_names(),
        }
    }

    fn with_db<T>(&mut self, f: impl FnOnce(&mut Db) -> T) -> Result<T, Fail> {
        let mut db = self.base.lock()?;
        let before = self.base.written();
        let out = f(&mut db);
        drop(db);
        self.base.settle(before)?;
        Ok(out)
    }

    /// Run one statement. A transaction starts in the engine at its first
    /// write (or SELECT ... FOR UPDATE), and from then on holds the rows it
    /// touches until it ends. Each read sees what is committed when it runs.
    fn statement(&mut self, stmt: Stmt, locking: bool, fill: Option<Arc<sql::Fill>>) -> Result<Answer, Fail> {
        let may = std::mem::take(&mut self.handed.may);
        match stmt {
            // Each question is written down.
            Stmt::Ask(_) | Stmt::AskConfirm(_) if self.server.is_standby() => return Err(standby::read_only()),
            Stmt::Ask(q) => return self.ask(q),
            Stmt::AskConfirm(n) => return self.ask_confirm(n),
            Stmt::ShowQuestions => return self.show_questions(),
            Stmt::Call { name, args } => {
                let mut out = crate::proc::Results::default();
                crate::proc::call(self, None, &name, &args, &mut out, 0)?;
                let mut all: Vec<Answer> = out
                    .sets
                    .into_iter()
                    .filter_map(|o| match o {
                        Output::Rows { columns, rows } => Some(Answer::Rows { table: String::new(), columns, rows }),
                        Output::Done { .. } => None,
                    })
                    .collect();
                all.push(Answer::Done { affected: out.affected, last_id: None, matched: out.affected });
                return Ok(Answer::Many(all));
            }
            Stmt::SetVars(sets) => {
                crate::proc::set_vars(self, &sets)?;
                return Ok(Answer::Done { affected: 0, last_id: None, matched: 0 });
            }
            Stmt::ShowAskPrompt => {
                let rights = Arc::clone(&self.rights);
                let text = self.with_db(|db| ask::system_prompt(db, &|t| rights.may(Access::Read, t)))?;
                return Ok(Answer::Rows { table: String::new(), columns: vec![text_col("Prompt")], rows: vec![vec![Value::Text(text)]] });
            }
            _ => {}
        }
        let table = match &stmt {
            Stmt::Select(q) => match q.select().and_then(|s| s.from.as_ref()) {
                Some(sql::From::Table { name, .. }) => name.clone(),
                _ => String::new(),
            },
            Stmt::Describe(t) => t.clone(),
            _ => String::new(),
        };
        match stmt {
            Stmt::Begin => {
                // MySQL commits an open transaction and starts another.
                self.finish(Stmt::Commit)?;
                self.begun = true;
                return Ok(Answer::Done { affected: 0, last_id: None, matched: 0 });
            }
            Stmt::Commit | Stmt::Rollback => {
                self.finish_as(stmt, may)?;
                return Ok(Answer::Done { affected: 0, last_id: None, matched: 0 });
            }
            _ => {}
        }
        // A change to a table's definition commits an open transaction
        // first, as MySQL does, and runs by itself.
        if matches!(stmt, Stmt::Alter { .. } | Stmt::RenameTable(_) | Stmt::Truncate(_)) {
            self.finish(Stmt::Commit)?;
        }
        let writes = locking || matches!(stmt, Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::UpdateMany { .. } | Stmt::Delete { .. } | Stmt::CreateTable { .. } | Stmt::DropTable { .. } | Stmt::CreateIndex { .. } | Stmt::DropIndex { .. } | Stmt::CreateTop { .. } | Stmt::DropTop { .. } | Stmt::SetNextId { .. } | Stmt::CreateProcedure { .. } | Stmt::DropProcedure { .. });
        if writes && self.server.is_standby() {
            return Err(standby::read_only());
        }
        let mut begin = false;
        if writes && !self.open && (self.begun || !self.autocommit) {
            begin = true;
            self.open = true;
            self.begun = false;
        }
        let out = self.ask_for(stmt, fill, locking, begin, false, may && writes);
        self.ran(out, table)
    }

    /// What a statement gave, for its client.
    fn ran(&mut self, out: Result<Output, Fail>, table: String) -> Result<Answer, Fail> {
        if let Err(Fail(1213, ..)) = &out {
            // A deadlock rolls the whole transaction back, as in MySQL.
            self.open = false;
        }
        let out = out?;
        Ok(match out {
            Output::Rows { columns, rows } => Answer::Rows { table, columns, rows },
            Output::Done { affected, last_id, matched } => Answer::Done { affected, last_id, matched },
        })
    }

    /// ASK: the model writes SQL from the tables this account may read. A read
    /// runs at once with the account's rights; a change waits for ASK CONFIRM.
    /// The first result is the question's number, the SQL, the model's note and
    /// what came of it; a read's rows follow as a second result.
    fn ask(&mut self, question: String) -> Result<Answer, Fail> {
        let Some(model) = self.server.model.clone() else {
            return Err(Fail(1105, "HY000", "this server has no model for questions: start beengad with --ask <model>".into()));
        };
        let caps = self.server.caps;
        let rights = Arc::clone(&self.rights);
        let user = self.user.clone();
        let today = now_micros() / DAY_MICROS;
        let (system, used) = self.with_db(|db| {
            let used = db.questions().iter().filter(|q| q.user == user && !q.model.is_empty() && q.at / DAY_MICROS == today).count() as u64;
            (ask::system_prompt(db, &|t| rights.may(Access::Read, t)), used)
        })?;
        if used >= caps.per_day {
            return Err(Fail(1226, "42000", format!("this account has asked {used} questions today, its limit; the count starts again at midnight UTC")));
        }
        let (mut sql, mut note, mut model_name, mut tokens) = (String::new(), String::new(), model.name(), String::new());
        let tried;
        match model.write(&system, &question) {
            Err(e) => tried = Tried::Refused(e),
            Ok(r) => {
                model_name = r.model.clone();
                tokens = format!(" ({} tokens in, {} out)", r.input_tokens, r.output_tokens);
                match ask::parse_reply(&r.text) {
                    Err(e) => tried = Tried::Refused(e),
                    Ok((None, n)) => {
                        note = n;
                        tried = Tried::Refused("the model wrote no SQL".into());
                    }
                    Ok((Some(s), n)) => {
                        note = n;
                        tried = self.try_sql(&s, caps);
                        sql = s;
                    }
                }
            }
        }
        let at = now_micros();
        let (outcome_of, then, waits) = match tried {
            Tried::Ran(o, a) => (Some(o), Some(a), None),
            Tried::Refused(m) => (Some(format!("refused: {m}")), None, None),
            Tried::Waits(stmt) => (None, None, Some(stmt)),
        };
        let mut q = crate::db::Question { user: self.user.clone(), at, question, model: model_name, sql: sql.clone(), outcome: String::new() };
        let (id, outcome) = self.with_db(|db| {
            let next = db.questions().len() as u64 + 1;
            let outcome = outcome_of.clone().unwrap_or_else(|| format!("waits for ASK CONFIRM {next}")) + &tokens;
            q.outcome = outcome.clone();
            db.record_question(q).map(|id| (id, outcome))
        })??;
        if let Some(stmt) = waits {
            self.server.pending.lock().unwrap().insert(id, (self.user.clone(), stmt));
        }
        let head = Answer::Rows {
            table: String::new(),
            columns: ["Question", "SQL", "Note", "Outcome"].iter().map(|n| text_col(n)).collect(),
            rows: vec![vec![Value::Int(id as i64), if sql.is_empty() { Value::Null } else { Value::Text(sql) }, Value::Text(note), Value::Text(outcome)]],
        };
        Ok(match then {
            Some(a) => Answer::Many(vec![head, a]),
            None => head,
        })
    }

    /// Run the SQL a model wrote, if it's a read the caps allow; keep a change.
    fn try_sql(&mut self, sql_text: &str, caps: ask::Caps) -> Tried {
        let (text, locking) = sql::strip_locking(sql_text);
        if locking {
            return Tried::Refused("a read that locks rows isn't run from a question".into());
        }
        let mut stmts = match sql::parse(&text) {
            Ok(s) => s,
            Err(m) => return Tried::Refused(format!("the SQL doesn't parse: {m}")),
        };
        if stmts.len() != 1 {
            return Tried::Refused(format!("the model wrote {} statements; a question runs one", stmts.len()));
        }
        let stmt = stmts.remove(0);
        match &stmt {
            Stmt::Select(q) => {
                let q = q.clone();
                match self.with_db(|db| db.bound(&q)) {
                    Err(Fail(_, _, m)) => return Tried::Refused(m),
                    Ok(Err(e)) => return Tried::Refused(Fail::from(e).2),
                    Ok(Ok(b)) if b > caps.rows => {
                        return Tried::Refused(format!("it may read up to {b} rows, more than this account's limit of {} for a question", caps.rows))
                    }
                    Ok(Ok(_)) => {}
                }
            }
            Stmt::Explain(..) | Stmt::ShowTables | Stmt::ShowIndex(_) | Stmt::Describe(_) | Stmt::ShowTops => {}
            Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::UpdateMany { .. } | Stmt::Delete { .. } => return Tried::Waits(stmt),
            _ => return Tried::Refused("a question may read rows or suggest a change to rows, nothing else".into()),
        }
        match self.statement(stmt, false, None) {
            Ok(a) => {
                let o = match &a {
                    Answer::Rows { rows, .. } => format!("gave {} row{}", rows.len(), if rows.len() == 1 { "" } else { "s" }),
                    _ => "ran".into(),
                };
                Tried::Ran(o, a)
            }
            Err(Fail(_, _, m)) => Tried::Refused(m),
        }
    }

    /// ASK CONFIRM n: run the change question n suggested, with this account's rights.
    fn ask_confirm(&mut self, n: u64) -> Result<Answer, Fail> {
        let stmt = {
            let mut p = self.server.pending.lock().unwrap();
            match p.get(&n) {
                None => return Err(Fail(1105, "HY000", format!("question {n} has no change waiting: a change is confirmed once, by the account that asked, before the server restarts"))),
                Some((u, _)) if *u != self.user => return Err(Fail(1142, "42000", format!("question {n} was asked by another account"))),
                Some(_) => p.remove(&n).unwrap().1,
            }
        };
        let sql = self.with_db(|db| db.questions().get(n as usize - 1).map(|q| q.sql.clone()).unwrap_or_default())?;
        let result = self.statement(stmt, false, None);
        let outcome = match &result {
            Ok(Answer::Done { affected, .. }) => format!("changed {affected} row{}", if *affected == 1 { "" } else { "s" }),
            Ok(_) => "ran".into(),
            Err(Fail(_, _, m)) => format!("refused: {m}"),
        };
        let q = crate::db::Question { user: self.user.clone(), at: now_micros(), question: format!("CONFIRM {n}"), model: String::new(), sql, outcome };
        self.with_db(|db| db.record_question(q))??;
        result
    }

    /// SHOW QUESTIONS: this account's questions, or everyone's for an account with every right.
    fn show_questions(&mut self) -> Result<Answer, Fail> {
        let (all, user) = (self.rights.is_all(), self.user.clone());
        let rows = self.with_db(|db| {
            db.questions()
                .iter()
                .enumerate()
                .filter(|(_, q)| all || q.user == user)
                .map(|(i, q)| {
                    vec![
                        Value::Int(i as i64 + 1),
                        Value::Text(q.user.clone()),
                        Value::Ts(q.at as i64),
                        Value::Text(q.question.clone()),
                        Value::Text(q.model.clone()),
                        if q.sql.is_empty() { Value::Null } else { Value::Text(q.sql.clone()) },
                        Value::Text(q.outcome.clone()),
                    ]
                })
                .collect::<Vec<_>>()
        })?;
        let columns = ["Question", "User", "Asked at", "Asked", "Model", "SQL", "Outcome"].iter().map(|n| text_col(n)).collect();
        Ok(Answer::Rows { table: String::new(), columns, rows })
    }

    /// The questions tools and drivers ask that aren't about the data: settings,
    /// who am I, what version is this, what tables are there.
    fn housekeeping(&mut self, toks: &[Tok]) -> Result<Option<Answer>, Fail> {
        let word = |i: usize| match toks.get(i) {
            Some(Tok::Word(w)) => w.as_str(),
            _ => "",
        };
        let text = |s: &str| Value::Text(s.to_string());
        let rows = |names: &[&str], rows: Vec<Vec<Value>>| {
            Ok(Some(Answer::Rows { table: String::new(), columns: names.iter().map(|n| OutCol { name: n.to_string(), ty: None, shown: None }).collect(), rows }))
        };
        let pattern = toks.windows(2).rev().find_map(|w| match w {
            [Tok::Word(l), Tok::Str(p)] if l == "like" => Some(p.clone()),
            _ => None,
        });
        let matches = |name: &str| pattern.as_ref().is_none_or(|p| crate::db::like(&name.to_lowercase(), &p.to_lowercase()));
        let named = toks.windows(2).filter_map(|w| match w {
            [Tok::Word(f), Tok::Word(t) | Tok::Quoted(t)] if f == "from" || f == "in" || f == "table" => Some(t.clone()),
            _ => None,
        });
        let last_named = named.last();
        match word(0) {
            "set" => {
                // Every SET is taken; autocommit is the one that changes anything.
                let mut i = 1;
                while i < toks.len() {
                    let w = word(i).trim_start_matches('@').trim_start_matches("session.").trim_start_matches("local.").to_string();
                    if w == "foreign_key_checks" {
                        // Off only when told so plainly; a saved value (@old) turns it back on.
                        let off = match toks.get(i + 2) {
                            Some(Tok::Num(n)) => n == "0",
                            Some(Tok::Word(w)) => w == "off" || w == "false",
                            Some(Tok::Str(s)) => s == "0" || s.eq_ignore_ascii_case("off"),
                            _ => false,
                        };
                        if toks.get(i + 1) == Some(&Tok::Sym("=")) {
                            self.server.set_key_checks(self.conn_id, !off);
                        }
                    }
                    if w == "sql_mode" && toks.get(i + 1) == Some(&Tok::Sym("=")) {
                        let keeps = matches!(toks.get(i + 2), Some(Tok::Str(s)) if s.to_ascii_lowercase().contains("no_auto_value_on_zero"));
                        self.server.set_keeps_zero(self.conn_id, keeps);
                    }
                    if w == "autocommit" {
                        let v = toks.get(i + 2).map(|t| match t {
                            Tok::Num(n) => n.clone(),
                            Tok::Word(w) => w.clone(),
                            Tok::Str(s) => s.to_lowercase(),
                            _ => String::new(),
                        });
                        let on = matches!(v.as_deref(), Some("1" | "on" | "true"));
                        if on && !self.autocommit {
                            // Turning autocommit on commits an open transaction.
                            self.finish(Stmt::Commit)?;
                        }
                        self.autocommit = on;
                    }
                    i += 1;
                }
                return Ok(Some(Answer::Done { affected: 0, last_id: None, matched: 0 }));
            }
            // mysqldump writes these around each table's rows. They commit, as
            // in MySQL, and take no lock: a statement here is whole by itself.
            "lock" | "unlock" if matches!(word(1), "table" | "tables") => {
                if self.open {
                    self.finish(Stmt::Commit)?;
                }
                return Ok(Some(Answer::Done { affected: 0, last_id: None, matched: 0 }));
            }
            "use" => {
                let name = match toks.get(1) {
                    Some(Tok::Word(w) | Tok::Quoted(w)) => w.clone(),
                    _ => return Err(Fail(1064, "42000", "USE takes a database name".into())),
                };
                self.use_base(&name)?;
                return Ok(Some(Answer::Done { affected: 0, last_id: None, matched: 0 }));
            }
            "send" => return self.send_statement(toks).map(Some),
            "take" if word(1) == "over" && toks.get(2).is_none_or(|t| *t == Tok::Sym(";")) => return self.take_over().map(Some),
            "restore" if matches!(word(1), "database" | "schema") => return self.put_back(toks).map(Some),
            "create" | "drop" if matches!(word(1), "database" | "schema") => {
                let creating = word(0) == "create";
                let (guard, at) = if creating && word(2) == "if" && word(3) == "not" && word(4) == "exists" {
                    (true, 5)
                } else if !creating && word(2) == "if" && word(3) == "exists" {
                    (true, 4)
                } else {
                    (false, 2)
                };
                let name = match toks.get(at) {
                    Some(Tok::Word(w) | Tok::Quoted(w)) => w.clone(),
                    _ => return Err(Fail(1064, "42000", format!("{} DATABASE takes a name", word(0).to_uppercase()))),
                };
                // Character set and collation clauses are taken and change nothing: text is UTF-8.
                if !self.rights.is_all() {
                    return Err(Fail(1044, "42000", "making and dropping databases needs every right".into()));
                }
                let done = if creating { self.server.create_base(&name, guard)? } else { self.server.drop_base(&name, guard, &self.base)? };
                if !creating && done && base_name(&name).ok().as_deref() == Some(self.base.name.as_str()) {
                    // MySQL leaves a connection with no database; here it goes back to the main one.
                    self.base = self.server.main_base();
                }
                return Ok(Some(Answer::Done { affected: u64::from(done), last_id: None, matched: 0 }));
            }
            "show" => {
                let mut at = 1;
                let full = word(at) == "full";
                while ["full", "session", "global", "extended", "storage"].contains(&word(at)) {
                    at += 1;
                }
                let rights = Arc::clone(&self.rights);
                return match word(at) {
                    "standby" if self.rights.is_all() => rows(&["State", "Database", "Transactions", "Bytes_behind", "Seconds_ago", "Trouble"], self.show_standby()),
                    "backups" if self.rights.is_all() => rows(&["State", "Taken", "Databases", "Transactions", "Rows", "Trouble"], self.server.show_backups()),
                    "databases" | "schemas" => {
                        let mut names = self.names_seen();
                        names.insert(0, "information_schema".to_string());
                        rows(&["Database"], names.into_iter().filter(|n| matches(n)).map(|n| vec![Value::Text(n)]).collect())
                    }
                    "tables" => {
                        let names: Vec<String> = self.with_db(|db| db.tables().map(|t| t.name.clone()).filter(|n| matches(n)).collect())?;
                        if full {
                            rows(&[&format!("Tables_in_{}", self.base.name), "Table_type"], names.iter().map(|n| vec![text(n), text("BASE TABLE")]).collect())
                        } else {
                            rows(&[&format!("Tables_in_{}", self.base.name)], names.iter().map(|n| vec![text(n)]).collect())
                        }
                    }
                    "columns" | "fields" => {
                        let Some(t) = last_named else { return Err(Fail(1146, "42S02", "which table?".into())) };
                        if !rights.may(Access::Read, &t) {
                            return Err(Fail(1142, "42000", format!("reading {t} isn't allowed for this account")));
                        }
                        let (d, keys) = self.with_db(|db| (db.run(Stmt::Describe(t.clone())), db.column_keys(&t)))?;
                        let d = d?;
                        let out: Vec<Vec<Value>> = d
                            .rows()
                            .iter()
                            .filter(|r| matches(&r[0].to_string()))
                            .map(|r| {
                                let key = keys.iter().find(|(n, _)| text(n) == r[0]).map_or("", |(_, k)| *k);
                                let mut v = vec![r[0].clone(), r[1].clone()];
                                if full {
                                    v.push(Value::Null);
                                }
                                v.extend([r[2].clone(), text(key), r[3].clone(), text("")]);
                                if full {
                                    v.extend([text("select,insert,update"), r[4].clone()]);
                                }
                                v
                            })
                            .collect();
                        if full {
                            rows(&["Field", "Type", "Collation", "Null", "Key", "Default", "Extra", "Privileges", "Comment"], out)
                        } else {
                            rows(&["Field", "Type", "Null", "Key", "Default", "Extra"], out)
                        }
                    }
                    "create" if word(at + 1) == "table" => {
                        let Some(t) = last_named else { return Err(Fail(1146, "42S02", "which table?".into())) };
                        let ddl = self.with_db(|db| db.table(&t).map(|x| create_text(x, &db.index_defs(&t))))?;
                        match ddl {
                            Some(d) => rows(&["Table", "Create Table"], vec![vec![text(&t), text(&d)]]),
                            None => Err(Fail(1146, "42S02", format!("there's no table {t}"))),
                        }
                    }
                    "variables" => rows(&["Variable_name", "Value"], self.variables().into_iter().filter(|(k, _)| matches(k)).map(|(k, v)| vec![text(k), text(&v)]).collect()),
                    // How much of this database's size limit is used.
                    "usage" => {
                        let (used, limit) = self.with_db(|db| db.usage())?;
                        let n = |v: Option<u64>| v.map_or(Value::Null, |b| Value::Int(b as i64));
                        let mb = |v: Option<u64>| v.map_or(Value::Null, |b| text(&format!("{:.2}", b as f64 / (1 << 20) as f64)));
                        rows(&["Database", "Used_MB", "Limit_MB", "Used_bytes", "Limit_bytes"], vec![vec![text(&self.base.name), mb(used), mb(limit), n(used), n(limit)]])
                    }
                    "status" | "warnings" | "errors" | "plugins" | "processlist" | "triggers" | "events" | "procedure" | "function" => {
                        rows(&["Name", "Value"], vec![])
                    }
                    "engines" => rows(&["Engine", "Support", "Comment", "Transactions", "XA", "Savepoints"], vec![vec![text("beenga"), text("DEFAULT"), text("BeengaDB"), text("YES"), text("NO"), text("NO")]]),
                    "charset" | "character" => rows(&["Charset", "Description", "Default collation", "Maxlen"], vec![vec![text("utf8mb4"), text("UTF-8 Unicode"), text("utf8mb4_bin"), Value::Int(4)]]),
                    "collation" => rows(&["Collation", "Charset", "Id", "Default", "Compiled", "Sortlen"], vec![vec![text("utf8mb4_bin"), text("utf8mb4"), Value::Int(46), text("Yes"), text("Yes"), Value::Int(1)]]),
                    "grants" => rows(&["Grants"], vec![vec![text(&rights.text())]]),
                    "table" => {
                        let names: Vec<String> = self.with_db(|db| db.tables().map(|t| t.name.clone()).filter(|n| matches(n)).collect())?;
                        rows(&["Name", "Engine", "Version", "Row_format", "Rows", "Comment"], names.iter().map(|n| vec![text(n), text("beenga"), Value::Int(1), Value::Null, Value::Null, text("")]).collect())
                    }
                    _ => Ok(None),
                };
            }
            "select" => {}
            _ => return Ok(None),
        }
        // A catalogue this server doesn't have: no rows, so tools see "nothing there".
        let foreign = |w: &str| ["information_schema", "performance_schema", "mysql", "sys"].contains(&w);
        if toks.windows(2).any(|w| matches!(w, [Tok::Word(f), Tok::Word(t)] if (f == "from" || f == "join") && foreign(t.split('.').next().unwrap_or("")))) {
            return rows(&["nothing"], vec![]);
        }
        if toks.iter().any(|t| *t == Tok::Word("from".into())) {
            return Ok(None);
        }
        // SELECT with no FROM: answered here if it names a setting or a session function.
        let special = |t: &Tok| match t {
            Tok::Word(w) => w.starts_with("@@") || ["database", "schema", "version", "user", "current_user", "session_user", "system_user", "connection_id", "last_insert_id"].contains(&w.as_str()),
            _ => false,
        };
        if !toks.iter().any(special) {
            return Ok(None);
        }
        let vars = self.variables();
        let (mut names, mut vals, mut at) = (Vec::new(), Vec::new(), 1);
        loop {
            let (mut name, value) = match toks.get(at) {
                Some(Tok::Num(n)) => (n.clone(), text(n)),
                Some(Tok::Str(t)) => (t.clone(), text(t)),
                Some(Tok::Word(w)) if w.starts_with("@@") => {
                    let var = w.trim_start_matches("@@").rsplit('.').next().unwrap_or("").to_string();
                    let v = vars.iter().find(|(k, _)| *k == var).map(|(_, v)| text(v)).unwrap_or(Value::Null);
                    (w.clone(), v)
                }
                Some(Tok::Word(w)) if w.starts_with('@') => (w.clone(), self.vars.get(w).cloned().unwrap_or(Value::Null)),
                Some(Tok::Word(f)) => {
                    let paren = toks.get(at + 1) == Some(&Tok::Sym("(")) && toks.get(at + 2) == Some(&Tok::Sym(")"));
                    if paren {
                        at += 2;
                    }
                    let v = match f.as_str() {
                        "current_user" | "user" | "session_user" | "system_user" => text(&format!("{}@localhost", self.user)),
                        "connection_id" => Value::Int(self.conn_id as i64),
                        "version" => text(VERSION),
                        "database" | "schema" => text(&self.base.name),
                        "last_insert_id" => Value::Int(self.last_id as i64),
                        _ => return Ok(None),
                    };
                    (if paren { format!("{f}()") } else { f.clone() }, v)
                }
                _ => return Ok(None),
            };
            at += 1;
            if word(at) == "as" {
                name = match toks.get(at + 1) {
                    Some(Tok::Word(w) | Tok::Quoted(w) | Tok::Str(w)) => w.clone(),
                    _ => name,
                };
                at += 2;
            }
            names.push(name);
            vals.push(value);
            match toks.get(at) {
                None | Some(Tok::Sym(";")) => break,
                Some(Tok::Sym(",")) => at += 1,
                Some(Tok::Word(w)) if w == "limit" => break,
                _ => return Ok(None),
            }
        }
        let columns = names.iter().map(|n| OutCol { name: n.clone(), ty: None, shown: None }).collect();
        Ok(Some(Answer::Rows { table: String::new(), columns, rows: vec![vals] }))
    }

    fn variables(&self) -> Vec<(&'static str, String)> {
        let v = |s: &str| s.to_string();
        vec![
            ("auto_increment_increment", v("1")),
            ("autocommit", v(if self.autocommit { "ON" } else { "OFF" })),
            ("character_set_client", v("utf8mb4")),
            ("character_set_connection", v("utf8mb4")),
            ("character_set_results", v("utf8mb4")),
            ("character_set_server", v("utf8mb4")),
            ("collation_connection", v("utf8mb4_bin")),
            ("collation_server", v("utf8mb4_bin")),
            ("default_storage_engine", v("beenga")),
            ("hostname", v("localhost")),
            ("init_connect", v("")),
            ("interactive_timeout", v("28800")),
            ("license", v("Apache-2.0")),
            ("lower_case_table_names", v("1")),
            ("max_allowed_packet", v("67108864")),
            ("net_buffer_length", v("16384")),
            ("net_write_timeout", v("60")),
            ("performance_schema", v("OFF")),
            ("query_cache_size", v("0")),
            ("query_cache_type", v("OFF")),
            ("sql_mode", v("STRICT_ALL_TABLES")),
            ("system_time_zone", v("UTC")),
            ("time_zone", v("+00:00")),
            // From its first write a transaction runs alone; reads before that see
            // each commit as it lands. READ COMMITTED is the level that promises no more.
            ("transaction_isolation", v("READ-COMMITTED")),
            ("tx_isolation", v("READ-COMMITTED")),
            ("version", v(VERSION)),
            ("version_comment", v("BeengaDB")),
            ("wait_timeout", v("28800")),
        ]
    }
}

/// A table's definition as SQL, for SHOW CREATE TABLE: shared with the export.
pub use crate::port::create_text;

#[cfg(test)]
mod hardening {
    /// Seen without splitting: every way of writing them that the full
    /// reading finds, and no fewer.
    #[test]
    fn names_are_seen_in_any_case() {
        for q in ["SELECT 1 FROM information_schema.tables", "select 1 from INFORMATION_SCHEMA . TABLES", "SELECT 1 FROM `information_schema`.`tables`", "SELECT 1 FROM Information_Schema.tables"] {
            assert!(super::has(q, "information_schema"), "{q}");
        }
        assert!(super::info_sql("SELECT 1 FROM INFORMATION_SCHEMA.TABLES").is_some());
        assert!(super::info_sql("SELECT information FROM t").is_none() && !super::has("inf", "information_schema") && !super::has("", "x"));
        assert!(super::has("x", "x") && super::has("SELECT * FROM MyApp.t", "myapp"));
    }

    use super::*;

    fn account(name: &str, rights: &str) -> String {
        format!("{name}:pbkdf2-sha256:1000:{}:{}:{rights}\n", "ab".repeat(16), "cd".repeat(32))
    }

    #[test]
    fn a_query_of_only_comments_gets_ok() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut sess = Session { handed: Default::default(), server: &s, base: s.main_base(), rights: Arc::new(Rights::all()), user: "root".into(), conn_id: 1, autocommit: true, open: false, begun: false,
                                 last_id: 0, found_rows: false, no_eof: false, stmts: HashMap::new(), next_stmt: 1, vars: HashMap::new(), sending: Default::default() };
        for q in ["-- MySQL dump 10.13", "/*!40101 SET NAMES utf8mb4 */", "# a note", "  \n "] {
            // A /*! */ comment MySQL would run; here, as in a dump, it is only read past.
            assert!(matches!(sess.query(q), Ok(Answer::Done { affected: 0, .. })), "{q:?}");
        }
        assert!(sess.query("-- a comment\nSELEC 1").is_err(), "a statement after a comment is still read");
    }

    /// Many connections with the same prepared statements share their plans.
    /// Each kept its own once, and with 1,024 all were forgotten, over and over.
    #[test]
    fn connections_that_prepare_the_same_share_a_plan() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        for t in 0..10 {
            a.query(&format!("CREATE TABLE t{t} (n INT, w TEXT)")).map_err(|f| f.2).unwrap();
            a.query(&format!("INSERT INTO t{t} (n, w) VALUES (1, 'a'), (2, 'b')")).map_err(|f| f.2).unwrap();
        }
        let prepare = |text: &str| {
            let (stmt, params) = sql::parse_prepared(text).unwrap();
            Prepared { stmt, params, types: Vec::new(), locking: false, info: false, own: Default::default(), text: text.into() }
        };
        let texts: Vec<String> = (0..10).flat_map(|t| [format!("UPDATE t{t} SET n = n + ? WHERE id = ?"), format!("SELECT w FROM t{t} WHERE id = ? + ?"), format!("DELETE FROM t{t} WHERE n = ? AND id = ?")]).collect();
        let mut ids: HashMap<String, std::collections::BTreeSet<u64>> = HashMap::new();
        for _ in 0..200 {
            let mut c = session(&s);
            for text in &texts {
                let (stmt, fill) = prepare(text).with(vec![Value::Int(0), Value::Int(1)]).unwrap();
                let fill = fill.expect("a shape");
                ids.entry(text.clone()).or_default().insert(fill.shape.id);
                c.statement(stmt, false, Some(Arc::new(fill))).map_err(|f| f.2).unwrap();
            }
        }
        assert!(ids.len() == 30 && ids.values().all(|i| i.len() == 1), "{ids:?}");
        let (kept, not) = s.main_base().db.read().unwrap().kept_plans();
        assert!((20..=60).contains(&(kept + not)), "{kept} and {not} for 200 connections");
        // Other kinds of values are another shape, and so is what only looks the same.
        let p = prepare(&texts[1]);
        let other = p.with(vec![Value::Text("0".into()), Value::Int(1)]).unwrap().1.expect("a shape");
        assert!(!ids[&texts[1]].contains(&other.shape.id));
        let (stmt, params) = sql::parse_prepared("SELECT n FROM t1 WHERE id = ? + ?").unwrap();
        let wrong = Prepared { stmt, params, types: Vec::new(), locking: false, info: false, own: Default::default(), text: texts[1].as_str().into() };
        let (stmt, fill) = wrong.with(vec![Value::Int(0), Value::Int(1)]).unwrap();
        let fill = fill.expect("a shape");
        assert!(!ids[&texts[1]].contains(&fill.shape.id), "a shape is taken only for the statement it is");
        let Ok(Answer::Rows { rows, .. }) = a.statement(stmt, false, Some(Arc::new(fill))) else { panic!("rows") };
        assert_eq!(rows, [[Value::Int(1)]]);
    }

    /// A statement goes straight to the engine once one of its shape has. The
    /// ones the server answers itself share a shape with a FOR UPDATE that
    /// it doesn't, and must still be answered as before, in either order.
    #[test]
    fn a_shape_seen_before_is_answered_by_whoever_answered_it() {
        let run = |first: &[&str]| -> Vec<String> {
            let s = Server::new(Db::in_memory(), None, None);
            let mut a = session(&s);
            a.query("CREATE TABLE t (n INT, w TEXT)").map_err(|f| f.2).unwrap();
            a.query("INSERT INTO t (n, w) VALUES (1, 'a'), (2, 'b')").map_err(|f| f.2).unwrap();
            for q in first {
                let _ = a.query(q);
            }
            let asks = [
                "SELECT VERSION()", "SELECT VERSION() ", "SELECT USER() ", "SELECT DATABASE(), 5 ", "SELECT CONNECTION_ID()", "SELECT USER()", "SELECT * FROM mysql.user", "SELECT 7", "SELECT 8",
                "SELECT n FROM t WHERE w = 'b'", "SELECT n FROM t WHERE w = 'information_schema.tables'", "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = 't'",
                "UPDATE t SET n = n + 1 WHERE id = 1", "UPDATE t SET n = n + 5 WHERE id = 2", "SELECT SUM(n) FROM t", "DELETE FROM t WHERE id = 9", "SELECT n FROM t WHERE w = 'b",
            ];
            asks.iter().map(|q| match a.query(q) {
                Ok(Answer::Rows { columns, rows, .. }) => format!("{:?} {rows:?}", columns.iter().map(|c| &c.name).collect::<Vec<_>>()),
                Ok(Answer::Done { affected, .. }) => format!("ok {affected}"),
                Ok(_) => "many".into(),
                Err(f) => format!("E{} {}", f.0, f.2),
            }).collect()
        };
        let plain = run(&[]);
        let after = run(&["SELECT VERSION() FOR UPDATE", "SELECT DATABASE(), 6 FOR UPDATE", "SELECT CONNECTION_ID() FOR SHARE", "SELECT USER() FOR UPDATE", "SELECT * FROM mysql.user FOR UPDATE", "SELECT n FROM t WHERE w = 'c'", "UPDATE t SET n = n + 0 WHERE id = 7"]);
        assert_eq!(plain, after);
        assert!(plain[1].contains(VERSION) && plain[6].contains("nothing") && plain[9].contains("Int(2)") && plain[11].contains("Int(1)") && plain[12] == "ok 1" && plain[14].contains("9"), "{plain:?}");
    }

    /// The short way for the ends of a transaction does what reading them does.
    #[test]
    fn the_ends_of_a_transaction_are_the_same_however_written() {
        for end in ["", ";", " ", " -- done"] {
            let s = Server::new(Db::in_memory(), None, None);
            let mut a = session(&s);
            assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
            for (n, (begin, finish)) in [("BEGIN", "commit"), ("Start Transaction", "ROLLBACK"), ("begin", "Rollback"), ("START TRANSACTION", "COMMIT")].iter().enumerate() {
                assert_eq!(one(&mut a, &format!("{begin}{end}")), "ok");
                assert_eq!(one(&mut a, &format!("INSERT INTO t (n) VALUES ({n})")), "ok");
                assert!(a.open);
                assert_eq!(one(&mut a, &format!("{finish}{end}")), "ok");
                assert!(!a.open);
            }
            assert_eq!(one(&mut a, "SELECT n FROM t ORDER BY n"), "0,3");
        }
    }

    /// A transaction opens in the same turn as its first write, and is open
    /// whatever comes of that write: refused by the engine, by the account's
    /// rights, or made to wait.
    #[test]
    fn a_transaction_is_open_whatever_its_first_write_comes_to() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        for q in ["CREATE TABLE t (n INT UNIQUE)", "CREATE TABLE no (n INT)", "CREATE TABLE dark (n INT)", "INSERT INTO t (n) VALUES (1), (2), (3)"] {
            assert_eq!(one(&mut a, q), "ok");
        }
        a.rights = Arc::new(Rights::parse("read=t,no;write=t").unwrap());
        // The first is never a small write: it is refused with the database had alone.
        for first in ["SELECT n FROM dark WHERE id = 1 FOR UPDATE", "UPDATE t SET n = 2 WHERE id = 1", "UPDATE no SET n = 1", "INSERT INTO t (n) VALUES (1)", "UPDATE t SET nothing = 1 WHERE id = 1"] {
            for end in ["ROLLBACK", "COMMIT"] {
                assert_eq!(one(&mut a, "BEGIN"), "ok");
                assert!(one(&mut a, first).starts_with('E'), "{first}");
                assert!(a.open);
                assert_eq!(one(&mut a, "UPDATE t SET n = 30 WHERE id = 3"), "ok");
                // Not committed: another connection still sees 3.
                let mut b = session(&s);
                b.conn_id = 2;
                assert_eq!(one(&mut b, "SELECT COUNT(*) FROM t WHERE id = 1 AND n = 1"), "1");
                assert_eq!(one(&mut b, "SELECT n FROM t WHERE id = 3"), "3", "{first}");
                assert_eq!(one(&mut a, end), "ok");
                assert_eq!(one(&mut b, "SELECT n FROM t ORDER BY id"), if end == "COMMIT" { "1,2,30" } else { "1,2,3" }, "{first} {end}");
                assert_eq!(one(&mut a, "UPDATE t SET n = 3 WHERE id = 3"), "ok");
            }
        }
        // The first write waits: it runs in the transaction, opened once.
        let mut b = session(&s);
        b.conn_id = 2;
        assert_eq!(one(&mut b, "BEGIN"), "ok");
        assert_eq!(one(&mut b, "UPDATE t SET n = 20 WHERE id = 2"), "ok");
        std::thread::scope(|sc| {
            let s = &s;
            let h = sc.spawn(move || {
                let mut a = session(s);
                a.conn_id = 3;
                let got = [one(&mut a, "BEGIN"), one(&mut a, "UPDATE t SET n = n + 1 WHERE id = 2"), one(&mut a, "SELECT n FROM t WHERE id = 2"), one(&mut a, "ROLLBACK")];
                assert_eq!(got, ["ok", "ok", "21", "ok"]);
            });
            while s.main_base().turns.waiting.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            assert_eq!(one(&mut b, "COMMIT"), "ok");
            h.join().unwrap();
        });
        assert_eq!(one(&mut b, "SELECT n FROM t ORDER BY id"), "1,20,3");
    }

    /// Messages that come together are each answered, in order; one that
    /// comes a byte at a time, or is larger than what is read ahead, is read
    /// whole; and one that comes at once takes one read.
    #[test]
    fn messages_are_read_however_they_come() {
        struct Fed {
            left: std::collections::VecDeque<Vec<u8>>,
            out: Vec<u8>,
            reads: usize,
        }
        impl Read for Fed {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                let Some(mut p) = self.left.pop_front() else { return Ok(0) };
                let n = p.len().min(buf.len());
                buf[..n].copy_from_slice(&p[..n]);
                if n < p.len() {
                    p.drain(..n);
                    self.left.push_front(p);
                }
                Ok(n)
            }
        }
        impl Write for Fed {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.out.extend(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let long = format!("SELECT '{}', 3", "x".repeat(3 * READ_AHEAD));
        let texts = ["SELECT 71", "SELECT 72", &long, "SELECT 74"];
        let msgs: Vec<Vec<u8>> = texts
            .iter()
            .map(|t| {
                let mut b = ((t.len() + 1) as u32).to_le_bytes().to_vec();
                b.push(3);
                b.extend(t.as_bytes());
                b
            })
            .collect();
        let s = Server::new(Db::in_memory(), None, None);
        let run = |parts: Vec<Vec<u8>>| -> (Vec<u8>, usize) {
            let mut f = Fed { left: parts.into(), out: Vec::new(), reads: 0 };
            let mut a = session(&s);
            // It ends as a connection that is dropped does.
            assert_eq!(a.run(&mut f).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            (f.out, f.reads)
        };
        let (each, _) = run(msgs.clone());
        let at: Vec<usize> = ["71", "72", "xxx", "74"].iter().map(|n| each.windows(n.len()).position(|w| w == n.as_bytes()).expect(n)).collect();
        assert!(at.is_sorted(), "{at:?}");
        assert_eq!(run(vec![msgs.concat()]).0, each);
        assert_eq!(run(msgs.concat().into_iter().map(|b| vec![b]).collect()).0, each);
        // One read for each message, and one that finds the end.
        assert_eq!(run(vec![msgs[0].clone(), msgs[1].clone(), msgs[3].clone()]).1, 4);
    }

    /// A statement that waited runs again with its own values.
    #[test]
    fn a_statement_that_waited_runs_as_it_was_sent() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        for q in ["CREATE TABLE t (n INT, w TEXT)", "INSERT INTO t (n, w) VALUES (1, 'a'), (2, 'b'), (3, 'c')", "UPDATE t SET w = 'z' WHERE n = 9"] {
            a.query(q).map_err(|f| f.2).unwrap();
        }
        // By a shape, and one that has none (a comment), each blocked by the open transaction.
        for (i, q) in ["UPDATE t SET w = 'it''s 5', n = n + 40 WHERE id = 2", "UPDATE t /* no shape */ SET w = 'plain', n = n + 40 WHERE id = 2"].iter().enumerate() {
            for q in ["BEGIN", "UPDATE t SET n = 100 WHERE id = 2"] {
                a.query(q).map_err(|f| f.2).unwrap();
            }
            std::thread::scope(|sc| {
                let s = &s;
                let h = sc.spawn(move || {
                    let mut b = session(s);
                    b.conn_id = 2;
                    b.query(q).map(|_| ()).map_err(|f| f.2)
                });
                while s.main_base().turns.waiting.load(Ordering::SeqCst) == 0 {
                    std::thread::yield_now();
                }
                a.query("COMMIT").map_err(|f| f.2).unwrap();
                h.join().unwrap().unwrap();
            });
            let Ok(Answer::Rows { rows, .. }) = a.query("SELECT n, w FROM t ORDER BY id") else { panic!() };
            assert_eq!(format!("{rows:?}"), format!("[[Int(1), Text(\"a\")], [Int(140), Text(\"{}\")], [Int(3), Text(\"c\")]]", ["it's 5", "plain"][i]));
        }
        // An INSERT has no kept plan to take its values from.
        for q in ["CREATE UNIQUE INDEX t_n ON t (n)", "BEGIN", "DELETE FROM t WHERE n = 3"] {
            a.query(q).map_err(|f| f.2).unwrap();
        }
        std::thread::scope(|sc| {
            let s = &s;
            let h = sc.spawn(move || {
                let mut b = session(s);
                b.conn_id = 2;
                b.query("INSERT INTO t (n, w) VALUES (3, 'new')").map(|_| ()).map_err(|f| f.2)
            });
            while s.main_base().turns.waiting.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            a.query("COMMIT").map_err(|f| f.2).unwrap();
            h.join().unwrap().unwrap();
        });
        assert_eq!(one(&mut a, "SELECT w FROM t WHERE n = 3"), "new");
    }

    /// With group commit, a statement that wrote is answered only once what
    /// it wrote is synced, through a statement or through `with_db` (found
    /// missing by deliberate breaks).
    #[test]
    fn a_write_is_answered_only_once_it_is_synced() {
        let dir = std::env::temp_dir().join(format!("beenga-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk = crate::log::Disk::open(&dir.join("data"), crate::log::Flush::System).unwrap();
        let mut s = Server::new(Db::open_on(Box::new(disk)).unwrap().0, None, None);
        assert!(s.group_commit());
        let g = Arc::clone(s.main_base().group.as_ref().unwrap());
        let mut sess = Session { handed: Default::default(), server: &s, base: s.main_base(), rights: Arc::new(Rights::all()), user: "root".into(), conn_id: 1, autocommit: true, open: false, begun: false,
                                 last_id: 0, found_rows: false, no_eof: false, stmts: HashMap::new(), next_stmt: 1, vars: HashMap::new(), sending: Default::default() };
        for q in ["CREATE TABLE t (n INT)", "INSERT INTO t (n) VALUES (1)", "BEGIN", "INSERT INTO t (n) VALUES (2)", "COMMIT", "UPDATE t SET n = n + 1"] {
            assert!(sess.query(q).is_ok(), "{q}");
            assert!(g.synced() >= g.written(), "{q}: answered with {} bytes written and {} synced", g.written(), g.synced());
        }
        let before = g.written();
        assert!(sess.with_db(|db| db.execute("INSERT INTO t (n) VALUES (3)").unwrap()).is_ok());
        assert!(g.written() > before);
        assert!(g.synced() >= g.written(), "with_db: answered with {} bytes written and {} synced", g.written(), g.synced());
        drop(sess);
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The same for an INSERT of many rows, which has a way of its own.
    #[test]
    fn many_rows_are_answered_once_they_are_safe() {
        let dir = std::env::temp_dir().join(format!("beenga-many-safe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk = crate::log::Disk::open(&dir.join("data"), crate::log::Flush::System).unwrap();
        let mut s = Server::new(Db::open_on(Box::new(disk)).unwrap().0, None, None);
        assert!(s.group_commit());
        let g = Arc::clone(s.main_base().group.as_ref().unwrap());
        let mut sess = session(&s);
        assert_eq!(one(&mut sess, "CREATE TABLE t (n INT)"), "ok");
        for i in 1..=5 {
            let before = g.written();
            assert_eq!(one(&mut sess, &format!("INSERT INTO t (n) VALUES {}", vec!["(1)"; 40].join(","))), "ok");
            assert!(g.written() > before);
            assert!(g.synced() >= g.written(), "answered with {} bytes written and {} synced", g.written(), g.synced());
            assert_eq!(s.main_base().db.read().unwrap().batches(), i, "it had its own way");
        }
        drop(sess);
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn session(s: &Server) -> Session<'_> {
        Session { handed: Default::default(), server: s, base: s.main_base(), rights: Arc::new(Rights::all()), user: "root".into(), conn_id: 1, autocommit: true, open: false, begun: false,
                  last_id: 0, found_rows: false, no_eof: false, stmts: HashMap::new(), next_stmt: 1, vars: HashMap::new(), sending: Default::default() }
    }

    fn one(sess: &mut Session, q: &str) -> String {
        match sess.query(q) {
            Ok(Answer::Rows { rows, .. }) => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(","),
            Ok(_) => "ok".into(),
            Err(Fail(code, _, m)) => format!("E{code} {m}"),
        }
    }

    fn heads(sess: &mut Session, q: &str) -> Vec<String> {
        match sess.query(q) {
            Ok(Answer::Rows { columns, .. }) => columns.into_iter().map(|c| c.name).collect(),
            _ => panic!("{q}: no rows"),
        }
    }

    /// Plain reads share the database, so one runs while another
    /// reader has it. Every other statement has the database to itself: a
    /// write, and a SELECT ... FOR UPDATE, wait until the reader is done.
    #[test]
    fn plain_reads_share_the_database_and_other_statements_wait_for_them() {
        use std::sync::mpsc;
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (n) VALUES (1), (2)"), "ok");
        let base = s.main_base();
        let s = &s;
        std::thread::scope(|sc| {
            // A reader that hasn't finished: the database is held for reading.
            let held = base.db.read().unwrap();
            let (tx, rx) = mpsc::channel();
            for (conn, q) in [(2u32, "SELECT SUM(n) FROM t"), (3, "SELECT n FROM t WHERE id = 2")] {
                let tx = tx.clone();
                sc.spawn(move || {
                    let mut b = session(s);
                    b.conn_id = conn;
                    tx.send((q, one(&mut b, q))).unwrap();
                });
            }
            let mut got = vec![rx.recv_timeout(Duration::from_secs(5)).expect("a read waited for another reader"), rx.recv_timeout(Duration::from_secs(5)).expect("a read waited for another reader")];
            got.sort();
            assert_eq!(got, vec![("SELECT SUM(n) FROM t", "3".to_string()), ("SELECT n FROM t WHERE id = 2", "2".to_string())]);
            for (conn, q) in [(4u32, "INSERT INTO t (n) VALUES (4)"), (5, "SELECT n FROM t WHERE id = 1 FOR UPDATE"), (6, "EXPLAIN ANALYZE SELECT * FROM t")] {
                let tx = tx.clone();
                sc.spawn(move || {
                    let mut b = session(s);
                    b.conn_id = conn;
                    let r = one(&mut b, q);
                    tx.send((q, if q.starts_with("EXPLAIN") { "explained".to_string() } else { r })).unwrap();
                });
            }
            if let Ok((q, r)) = rx.recv_timeout(Duration::from_millis(400)) {
                panic!("{q} ran while a reader had the database: {r}");
            }
            drop(held);
            let mut got: Vec<_> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(5)).expect("a statement never ran after the reader went")).collect();
            got.sort();
            assert_eq!(got, vec![("EXPLAIN ANALYZE SELECT * FROM t", "explained".to_string()), ("INSERT INTO t (n) VALUES (4)", "ok".to_string()), ("SELECT n FROM t WHERE id = 1 FOR UPDATE", "1".to_string())]);
        });
        assert_eq!(one(&mut a, "SELECT SUM(n) FROM t"), "7");
    }

    /// A plain read is given the row as it was committed, at once, however
    /// long the other transaction stays open. One that locks it waits.
    #[test]
    fn a_read_doesnt_wait_for_a_change_not_committed() {
        let mut s = Server::new(Db::in_memory(), None, None);
        s.lock_wait = Duration::from_millis(300);
        let (mut a, mut b) = (session(&s), session(&s));
        b.conn_id = 2;
        for q in ["CREATE TABLE t (n INT)", "INSERT INTO t (n) VALUES (1), (2)", "BEGIN", "UPDATE t SET n = 10 WHERE id = 1", "DELETE FROM t WHERE id = 2", "INSERT INTO t (n) VALUES (3)"] {
            assert_eq!(one(&mut a, q), "ok");
        }
        for _ in 0..2 {
            assert_eq!(one(&mut b, "SELECT id, n FROM t"), "1|1,2|2");
            assert_eq!(one(&mut b, "SELECT n FROM t WHERE id = 1"), "1");
            assert_eq!(one(&mut a, "SELECT id, n FROM t"), "1|10,3|3");
            // The same inside a transaction of its own.
            assert_eq!(one(&mut b, "BEGIN"), "ok");
        }
        assert!(one(&mut b, "SELECT n FROM t WHERE id = 1 FOR UPDATE").starts_with("E1205"));
        assert_eq!(one(&mut a, "COMMIT"), "ok");
        assert_eq!(one(&mut b, "SELECT id, n FROM t"), "1|10,3|3", "read committed: the next statement sees it");
    }

    /// A read that needs a row another connection changed and hasn't
    /// committed waits, and is woken when that transaction ends; past the
    /// lock wait it gets 1205. Starts with the change already made.
    #[test]
    fn a_read_of_an_uncommitted_change_waits_and_is_woken() {
        use std::sync::mpsc;
        let mut s = Server::new(Db::in_memory(), None, None);
        s.lock_wait = Duration::from_millis(1500);
        let mut a = session(&s);
        // As a read that can't take the change away does.
        s.main_base().db.alone().unwrap().set_past(false);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (n) VALUES (1), (2)"), "ok");
        let s = &s;
        for (end, want) in [("COMMIT", "10"), ("ROLLBACK", "1")] {
            assert_eq!(one(&mut a, "BEGIN"), "ok");
            assert_eq!(one(&mut a, "UPDATE t SET n = 10 WHERE id = 1"), "ok");
            std::thread::scope(|sc| {
                let (tx, rx) = mpsc::channel();
                sc.spawn(move || {
                    let mut b = session(s);
                    b.conn_id = 2;
                    // A row it didn't change is read at once.
                    tx.send(one(&mut b, "SELECT n FROM t WHERE id = 2")).unwrap();
                    let t0 = Instant::now();
                    tx.send(one(&mut b, "SELECT n FROM t WHERE id = 1")).unwrap();
                    tx.send(format!("{}", t0.elapsed().as_millis())).unwrap();
                });
                assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "2");
                assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "a read saw or skipped a change not committed");
                assert_eq!(one(&mut a, end), "ok");
                assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), want, "after {end}");
                let waited: u64 = rx.recv_timeout(Duration::from_secs(5)).unwrap().parse().unwrap();
                assert!(waited < 1200, "after {end} the read ran only when its wait ran out ({waited} ms): it wasn't woken");
            });
            assert_eq!(one(&mut a, "UPDATE t SET n = 1 WHERE id = 1"), "ok");
        }
        // Never ended: 1205 once the lock wait is over, and nothing read.
        assert_eq!(one(&mut a, "BEGIN"), "ok");
        assert_eq!(one(&mut a, "UPDATE t SET n = 10 WHERE id = 1"), "ok");
        let mut b = session(s);
        b.conn_id = 2;
        let t0 = Instant::now();
        let r = one(&mut b, "SELECT n FROM t WHERE id = 1");
        assert!(r.starts_with("E1205"), "{r}");
        assert!(t0.elapsed() >= Duration::from_millis(1400) && t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
        assert_eq!(one(&mut a, "ROLLBACK"), "ok");
        assert_eq!(one(&mut b, "SELECT n FROM t WHERE id = 1"), "1");
    }

    /// A small write that waits for another's row is counted while it waits,
    /// is woken by whoever has it, and is counted no longer.
    #[test]
    fn a_small_write_that_waits_is_counted_and_woken() {
        let mut s = Server::new(Db::in_memory(), None, None);
        s.lock_wait = Duration::from_secs(20);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT NOT NULL)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (n) VALUES (1)"), "ok");
        assert_eq!(one(&mut a, "UPDATE t SET n = 1 WHERE id = 1"), "ok");
        let s = &s;
        let waiting = || s.main_base().turns.waiting.load(Ordering::SeqCst);
        let made = || s.main_base().db.read().unwrap().small_made();
        for (end, want) in [("COMMIT", "11"), ("ROLLBACK", "12")] {
            assert_eq!(one(&mut a, "BEGIN"), "ok");
            assert_eq!(one(&mut a, "UPDATE t SET n = 10 WHERE id = 1"), "ok");
            let was = made();
            std::thread::scope(|sc| {
                let h = sc.spawn(move || {
                    let mut b = session(s);
                    b.conn_id = 2;
                    let t0 = Instant::now();
                    assert_eq!(one(&mut b, "UPDATE t SET n = n + 1 WHERE id = 1"), "ok");
                    t0.elapsed()
                });
                let t0 = Instant::now();
                while waiting() != 1 && t0.elapsed() < Duration::from_secs(5) {
                    std::thread::yield_now();
                }
                let seen = waiting();
                assert_eq!(one(&mut a, end), "ok");
                let waited = h.join().unwrap();
                assert_eq!(seen, 1, "who waits is counted");
                assert!(waited < Duration::from_secs(15), "it wasn't woken: {waited:?}");
            });
            assert!(made() > was, "it ran beside others");
            assert_eq!(waiting(), 0, "no one waits any more");
            assert_eq!(one(&mut a, "SELECT n FROM t WHERE id = 1"), want);
        }
    }

    /// While there are writes about, a read by id goes beside them, with the
    /// account's rights looked at; with none for a while it goes with the other reads.
    #[test]
    fn a_read_goes_beside_writes_while_there_are_any() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        for q in ["CREATE TABLE near (n INT NOT NULL)", "CREATE TABLE dark (n INT NOT NULL)", "INSERT INTO near (n) VALUES (1), (2)", "INSERT INTO dark (n) VALUES (7)", "SELECT n FROM near WHERE id = 1", "SELECT n FROM dark WHERE id = 1"] {
            assert!(!one(&mut a, q).starts_with('E'), "{q}");
        }
        let beside = || s.main_base().db.read().unwrap().small_reads();
        for _ in 0..3 {
            one(&mut a, "UPDATE near SET n = n + 1 WHERE id = 1");
        }
        let was = beside();
        assert_eq!(one(&mut a, "SELECT n FROM near WHERE id = 1"), "4");
        assert_eq!(beside(), was + 1, "beside writes");
        assert_eq!(one(&mut a, "SELECT n FROM dark WHERE id = 1"), "7");
        assert_eq!(beside(), was + 2);
        let mut b = session(&s);
        b.conn_id = 2;
        b.rights = Arc::new(Rights::parse("read=near;write=near").unwrap());
        assert!(one(&mut b, "SELECT n FROM dark WHERE id = 1").starts_with("E1142"), "{}", one(&mut b, "SELECT n FROM dark WHERE id = 1"));
        for _ in 0..2 * WRITES_ABOUT {
            assert_eq!(one(&mut a, "SELECT n FROM near WHERE id = 2"), "2");
        }
        let was = beside();
        assert_eq!(one(&mut a, "SELECT n FROM near WHERE id = 1"), "4");
        assert_eq!(beside(), was, "no writes about");
        assert_eq!(one(&mut a, "UPDATE near SET n = 9 WHERE id = 1"), "ok");
        assert_eq!(one(&mut a, "SELECT n FROM near WHERE id = 1"), "9");
        assert_eq!(beside(), was + 1, "one came");
    }

    /// A report that panics takes its own connection with it, and no other.
    #[test]
    fn a_panic_in_a_report_leaves_the_database() {
        let s = Server::new(Db::in_memory(), None, None);
        let base = s.main_base();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _fold = Folding(&base);
            std::panic::resume_unwind(Box::new("a block the report couldn't read"));
        }));
        assert!(r.is_err());
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
    }

    /// Many connections that wait for each other all the time,
    /// with automatic checkpoints: no one waits long, and nothing is lost.
    #[test]
    fn no_one_is_forgotten() {
        use crate::db::Paging;
        use crate::log::{Disk, Flush};
        for prepared in [false, true] {
            let dir = std::env::temp_dir().join(format!("beenga-second-wait-{}-{prepared}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("db.log");
            let db = Db::open_paged(Paging { every: 400, cache: 1 << 14, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::System)?))).unwrap().0;
            let mut s = Server::new(db, None, None);
            s.group_commit();
            s.lock_wait = Duration::from_secs(8);
            let mut a = session(&s);
            for q in ["CREATE TABLE acc (n INT NOT NULL, v INT NOT NULL)", "CREATE INDEX by_v ON acc (v)", "CREATE TABLE note (who INT NOT NULL)", "INSERT INTO acc (n, v) VALUES (0,0),(0,0),(0,0),(0,0),(0,0)"] {
                assert_eq!(one(&mut a, q), "ok");
            }
            let s = &s;
            let until = Instant::now() + Duration::from_secs(2);
            let got: Vec<(i64, i64, Duration, u64, u64)> = std::thread::scope(|sc| {
                let hs: Vec<_> = (0..12u32).map(|w| sc.spawn(move || {
                    let mut c = session(s);
                    c.conn_id = 10 + w;
                    let (mut sum, mut notes, mut most, mut dead, mut late) = (0, 0, Duration::ZERO, 0, 0);
                    let mut r = 0x9e37_79b9_7f4a_7c15u64 ^ ((w as u64) << 30);
                    let mut below = |n: u64| { r ^= r << 13; r ^= r >> 7; r ^= r << 17; (r >> 11) % n };
                    'next: while Instant::now() < until {
                        let mut mine = 0;
                        let mut steps = vec!["BEGIN".to_string()];
                        for _ in 0..1 + below(3) {
                            let id = 1 + below(5);
                            steps.push(match below(6) {
                                0 | 1 => { mine += 1; format!("UPDATE acc SET n = n + 1 WHERE id = {id}") }
                                2 => { mine += 1; format!("UPDATE acc SET n = n + 1, v = {w} WHERE id = {id}") }
                                3 => format!("UPDATE acc SET v = {w} WHERE id = {id}"),
                                4 => format!("SELECT n FROM acc WHERE id = {id} FOR UPDATE"),
                                _ => format!("SELECT n FROM acc WHERE id = {id}"),
                            });
                        }
                        steps.push(format!("INSERT INTO note (who) VALUES ({w})"));
                        let back = below(5) == 0;
                        steps.push(if back { "ROLLBACK" } else { "COMMIT" }.to_string());
                        for q in &steps {
                            let t = Instant::now();
                            let o = one(&mut c, q);
                            most = most.max(t.elapsed());
                            if o.starts_with("E1213") { dead += 1; continue 'next; }
                            if o.starts_with("E1205") { late += 1; one(&mut c, "ROLLBACK"); continue 'next; }
                            assert!(!o.starts_with('E'), "{q}: {o}");
                        }
                        if !back { sum += mine; notes += 1; }
                    }
                    (sum, notes, most, dead, late)
                })).collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let sum: i64 = got.iter().map(|g| g.0).sum();
            let notes: i64 = got.iter().map(|g| g.1).sum();
            eprintln!("{notes} committed, longest statement {:?}, {} deadlocks, {} gave up", got.iter().map(|g| g.2).max().unwrap(), got.iter().map(|g| g.3).sum::<u64>(), got.iter().map(|g| g.4).sum::<u64>());
            assert_eq!(one(&mut a, "SELECT SUM(n) FROM acc"), sum.to_string());
            assert_eq!(one(&mut a, "SELECT COUNT(*) FROM note"), notes.to_string());
            assert_eq!(got.iter().map(|g| g.4).sum::<u64>(), 0, "someone waited 8 seconds");
            assert_eq!(s.main_base().turns.waiting.load(Ordering::SeqCst), 0);
            let base = s.main_base();
            base.db.read().unwrap().check_kept().unwrap();
            base.db.read().unwrap().check_indexes().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Where every write is a small one, a checkpoint that is due is written.
    #[test]
    fn small_writes_alone_bring_the_checkpoint() {
        use crate::db::Paging;
        use crate::log::{Disk, Flush};
        let dir = std::env::temp_dir().join(format!("beenga-small-cp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("db.log");
        let db = Db::open_paged(Paging { every: 200, ..Paging::new(dir.join("db.pages")) }, |_| Ok(Box::new(Disk::open(&log, Flush::Never)?))).unwrap().0;
        let s = Server::new(db, None, None);
        let mut a = session(&s);
        // A name no other test uses: plans are shared by a statement's text, and
        // with them whether it is worth trying as a small write.
        assert_eq!(one(&mut a, "CREATE TABLE saved (n INT NOT NULL)"), "ok");
        assert_eq!(one(&mut a, &format!("INSERT INTO saved (n) VALUES {}", vec!["(0)"; 500].join(","))), "ok");
        assert_eq!(one(&mut a, "UPDATE saved SET n = 1 WHERE id = 1"), "ok");
        let (changed, made) = (|| s.main_base().db.read().unwrap().changed(), || s.main_base().db.read().unwrap().small_made());
        while s.main_base().db.read().unwrap().checkpoint_running() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let r = one(&mut a, "CHECKPOINT");
        assert!(!r.starts_with('E'), "{r}");
        assert_eq!(changed(), 0);
        let was = made();
        for i in 0..1100 {
            assert_eq!(one(&mut a, &format!("UPDATE saved SET n = {i} WHERE id = {}", 1 + i % 500)), "ok");
        }
        assert!(made() - was >= 1090, "all small, or nearly: {}", made() - was);
        let t0 = Instant::now();
        while (changed() >= 200 || s.main_base().db.read().unwrap().checkpoint_running()) && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(changed() < 200, "no checkpoint came: {} changed", changed());
        drop(a);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Statements that wait in line while the database is taken, then run
    /// together: each connection gets its own answer, under its own rights,
    /// and one that is refused changes nothing.
    #[test]
    fn statements_run_together_answer_each_connection_with_its_own() {
        use std::sync::mpsc;
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        for q in [
            "CREATE TABLE t (n INT, k INT UNIQUE)",
            "INSERT INTO t (n, k) VALUES (1, 1), (2, 2), (3, 3)",
            // Run once, so each shape is known to be short.
            "UPDATE t SET n = n + 0 WHERE id = 1",
            "UPDATE t SET n = n + 0 WHERE k = 1",
            "DELETE FROM t WHERE id = 99",
        ] {
            assert_eq!(one(&mut a, q), "ok");
        }
        // @variables a statement assigns are worked out where they are kept.
        assert_eq!(one(&mut a, "SET @last = 0"), "ok");
        let base = s.main_base();
        let s = &s;
        for round in 0..20 {
            assert_eq!(one(&mut a, "DELETE FROM t"), "ok");
            assert_eq!(one(&mut a, "INSERT INTO t (id, n, k) VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3)"), "ok");
            std::thread::scope(|sc| {
                let held = base.db.read().unwrap();
                let (tx, rx) = mpsc::channel();
                let sent = [
                    ("UPDATE t SET n = n + 10 WHERE id = 1", true, "ok 1"),
                    ("UPDATE t SET n = n + 10 WHERE id = 77", true, "ok 0"),
                    ("UPDATE t SET n = n + 100 WHERE k = 2", false, "E1142"),
                    ("INSERT INTO t (id, n, k) VALUES (10, 50, 2)", true, "E1062"),
                    ("INSERT INTO t (id, n, k) VALUES (11, 60, 4)", true, "ok 1"),
                    ("INSERT INTO t (id, n, k) VALUES (12, 70, 5)", false, "E1142"),
                    ("DELETE FROM t WHERE id = 3", true, "ok 1"),
                    ("SELECT (@v := n) FROM t WHERE id = 2 FOR UPDATE", true, "2"),
                ];
                for (i, (q, may, want)) in sent.into_iter().enumerate() {
                    let tx = tx.clone();
                    sc.spawn(move || {
                        let mut b = session(s);
                        b.conn_id = 10 + i as u32;
                        if !may {
                            b.rights = Arc::new(Rights::parse("read=t").unwrap());
                        }
                        let got = all(&mut b, q).join(";");
                        let kept = if q.contains("@v") { one(&mut b, "SELECT @v") } else { "2".into() };
                        tx.send((q, got, want, kept)).unwrap();
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
                drop(held);
                for _ in 0..8 {
                    let (q, got, want, kept) = rx.recv_timeout(Duration::from_secs(10)).expect("a statement never ran");
                    assert!(got.starts_with(want), "round {round}: {q}: {got}, not {want}");
                    assert_eq!(kept, "2");
                }
            });
            let left = one(&mut a, "SELECT id, n FROM t WHERE id IN (1, 2, 11, 12) ORDER BY id");
            assert_eq!(left, "1|11,2|2,11|60");
        }
    }

    /// Many connections load at once, each many rows at a time, while others
    /// change rows one by one: all are there, each INSERT's ids follow each
    /// other from the one it was told, and it had the shorter way.
    #[test]
    fn many_rows_go_in_from_many_connections_at_once() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (who INT NOT NULL, n INT NOT NULL, KEY (n))"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (who, n) VALUES (99, 0), (99, 0)"), "ok");
        std::thread::scope(|sc| {
            for c in 0..8u32 {
                let s = &s;
                sc.spawn(move || {
                    let mut x = session(s);
                    x.conn_id = 10 + c;
                    for i in 0..20 {
                        if c >= 6 {
                            assert_eq!(one(&mut x, "UPDATE t SET n = n + 1 WHERE id = 1"), "ok");
                            continue;
                        }
                        let rows: Vec<String> = (0..50).map(|k| format!("({c}, {})", i * 50 + k)).collect();
                        let first = match x.query(&format!("INSERT INTO t (who, n) VALUES {}", rows.join(","))) {
                            Ok(Answer::Done { affected: 50, last_id: Some(id), .. }) => id,
                            _ => panic!("refused"),
                        };
                        assert_eq!(one(&mut x, &format!("SELECT COUNT(*), MIN(n), MAX(n) FROM t WHERE who = {c} AND id BETWEEN {first} AND {}", first + 49)), format!("50|{}|{}", i * 50, i * 50 + 49));
                    }
                });
            }
        });
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM t"), "6002");
        assert_eq!(one(&mut a, "SELECT n FROM t WHERE id = 1"), "40");
        let db = s.main_base();
        let db = db.db.read().unwrap();
        assert_eq!(db.batches(), 121);
        db.check_kept().unwrap();
        db.check_indexes().unwrap();
    }

    /// One in a transaction, or of an account that may not, isn't let through by it.
    #[test]
    fn many_rows_need_the_right_and_keep_to_a_transaction() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        let many = format!("INSERT INTO t (n) VALUES {}", vec!["(1)"; 40].join(","));
        let mut b = session(&s);
        b.conn_id = 2;
        b.rights = Arc::new(Rights::parse("read=t").unwrap());
        assert!(one(&mut b, &many).starts_with("E1142"));
        for q in ["BEGIN", &many, "ROLLBACK"] {
            assert_eq!(one(&mut a, q), "ok");
        }
        assert_eq!(one(&mut a, "SET autocommit = 0"), "ok");
        assert_eq!(one(&mut a, &many), "ok");
        assert_eq!(one(&mut a, "ROLLBACK"), "ok");
        assert_eq!(one(&mut a, "SET autocommit = 1"), "ok");
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM t"), "0");
        assert_eq!(one(&mut a, &many), "ok");
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM t"), "40");
        // An id of 0 is kept only by who said so, whichever way it goes.
        let zeros = format!("INSERT INTO t (id, n) VALUES {}", vec!["(0, 1)"; 40].join(","));
        assert_eq!(one(&mut a, &zeros), "ok");
        assert_eq!(one(&mut a, "SET sql_mode = 'NO_AUTO_VALUE_ON_ZERO'"), "ok");
        assert!(one(&mut a, &zeros).starts_with('E'));
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM t"), "80");
    }

    /// Alone, with a name, in a sum and as a value, the second time as the first.
    #[test]
    fn the_last_id_made_can_be_asked_for_anywhere() {
        let s = Server::new(Db::in_memory(), None, None);
        let (mut a, mut b) = (session(&s), session(&s));
        b.conn_id = 2;
        // Answered as over the wire: what was made is noted as it is sent.
        let put = |x: &mut Session, q: &str| {
            let (answer, mut out) = (x.query(q), Vec::new());
            assert!(matches!(answer, Ok(Answer::Done { .. })), "{q}");
            x.send(&mut out, &mut 1, q, answer, false);
        };
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        put(&mut b, "INSERT INTO t (n) VALUES (1)");
        for first in [2, 6] {
            put(&mut a, "INSERT INTO t (n) VALUES (1), (2), (3)");
            for (q, want) in [("SELECT LAST_INSERT_ID()", first), ("SELECT LAST_INSERT_ID() AS id", first), ("SELECT last_insert_id() + 1 AS x", first + 1), ("SELECT id FROM t WHERE id = LAST_INSERT_ID()", first)] {
                assert_eq!(one(&mut a, q), want.to_string(), "{q}");
            }
            put(&mut a, "INSERT INTO t (n) VALUES (LAST_INSERT_ID() * 100)");
            assert_eq!(one(&mut a, "SELECT n FROM t ORDER BY id DESC LIMIT 1"), (first * 100).to_string());
        }
        assert_eq!(one(&mut b, "SELECT LAST_INSERT_ID() AS id"), "1");
        assert_eq!(heads(&mut b, "SELECT LAST_INSERT_ID() AS id"), ["id"]);
    }

    /// What may be run for another connection: a shape short the last time.
    #[test]
    fn only_what_was_short_before_is_run_for_another() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        let q = |text: &str| {
            let x = sql::shaped(text).expect("a shape");
            (quick(&x.stmt, Some(&x.fill)), x.fill.shape.took.load(Ordering::Relaxed))
        };
        assert_eq!(q("UPDATE t SET n = 5 WHERE n < 900"), (false, u32::MAX), "never run");
        // On a busy machine a short one can take long now and then: once is enough.
        assert!((0..50).any(|_| {
            assert_eq!(one(&mut a, "UPDATE t SET n = 5 WHERE n < 800"), "ok");
            q("UPDATE t SET n = 5 WHERE n < 900").0
        }), "short when it ran");
        for _ in 0..3 {
            let rows = vec!["(1)"; 20_000].join(",");
            assert_eq!(one(&mut a, &format!("INSERT INTO t (n) VALUES {rows}")), "ok");
        }
        assert_eq!(one(&mut a, "UPDATE t SET n = 5 WHERE n < 800"), "ok");
        assert!(!q("UPDATE t SET n = 5 WHERE n < 900").0, "long when it last ran");
        let plain = |text: &str| quick(&sql::parse(text).unwrap().remove(0), None);
        assert!(plain("INSERT INTO t (n) VALUES (1), (2)") && plain("COMMIT"));
        assert!(!plain("INSERT INTO t (n) SELECT n FROM t") && !plain("ROLLBACK") && !plain("DELETE FROM t"));
        assert!(!plain(&format!("INSERT INTO t (n) VALUES {}", vec!["(1)"; 17].join(","))));
        assert!(!plain("INSERT INTO t (n) VALUES ((SELECT COUNT(*) FROM t))"));
        // One that assigns an @variable never is, sent as text or prepared, however short.
        for (text, values) in [("SELECT (@v := n) FROM t WHERE id = 1", vec![]), ("SELECT (@v := n) FROM t WHERE id = ?", vec![Value::Int(1)]), ("UPDATE t SET n = (@v := n + 1) WHERE id = ?", vec![Value::Int(1)]), ("INSERT INTO t (n) VALUES (@v := ?)", vec![Value::Int(1)])] {
            assert!(sql::shaped(text).is_none(), "{text}");
            let (stmt, params) = sql::parse_prepared(text).unwrap();
            let p = Prepared { stmt, params, types: Vec::new(), locking: false, info: false, own: Default::default(), text: "".into() };
            for _ in 0..2 {
                let (stmt, fill) = p.with(values.clone()).unwrap();
                assert!(!quick(&stmt, fill.as_ref()), "{text}");
                let _ = a.statement(stmt, false, fill.map(Arc::new));
            }
        }
    }

    /// What `ask_for` does when the line is busy, without the luck of finding
    /// it so: the job is run by hand, as whoever leads would, and what came
    /// of it handed back. Gives the answer as the client is sent it.
    fn sent_in(sess: &mut Session, q: &str, ends: bool) -> Vec<u8> {
        let base = Arc::clone(&sess.base);
        let ask = Asked { lock_wait: sess.server.lock_wait, how: sess.server.how(sess.conn_id), conn: sess.conn(), fill: None, locking: false, rights: Arc::clone(&sess.rights), start: Instant::now() };
        if ends {
            assert!(std::mem::take(&mut sess.open));
        }
        let (_, copy, job) = base.put(&ask, sql::parse(q).unwrap().remove(0), false);
        let step = job(&mut base.db.alone().unwrap());
        sess.handed.sent = Some(Box::new(Sent { base, ask, copy, ends, seq: 1, sql: q.into(), binary: false }));
        let mut out = Vec::new();
        sess.resume(line::At::Ran(step), &mut out);
        assert!(!sess.away());
        out
    }

    /// Others commit all the time: a change in an open transaction waits for
    /// none of that, and a commit for its own entry, which is there whole.
    #[test]
    fn a_statement_waits_only_for_what_it_wrote_itself() {
        let dir = std::env::temp_dir().join(format!("beenga-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk = crate::log::Disk::open(&dir.join("data"), crate::log::Flush::System).unwrap();
        let mut s = Server::new(Db::open_on(Box::new(disk)).unwrap().0, None, None);
        assert!(s.group_commit());
        let mut a = session(&s);
        // A name no other test has: whether a statement is worth trying the small
        // way is remembered by its shape, for all that runs in one program.
        assert_eq!(one(&mut a, "CREATE TABLE waits_own (n INT)"), "ok");
        for _ in 0..2 {
            assert_eq!(one(&mut a, "INSERT INTO waits_own (n) VALUES (0)"), "ok");
        }
        let base = s.main_base();
        let g = Arc::clone(base.group.as_ref().unwrap());
        // Asked of the small way, as connection `conn`: how far it waits.
        let upto = |conn: u32, q: &str| {
            let (stmt, fill) = match sql::shaped(q) {
                Some(x) => (x.stmt, Some(Arc::new(x.fill))),
                None => (sql::parse(q).unwrap().remove(0), None),
            };
            let ask = Asked { lock_wait: s.lock_wait, how: s.how(conn), conn: conn as Conn, fill, locking: false, rights: Arc::new(Rights::all()), start: Instant::now() };
            match base.beside(&ask, &stmt, false) {
                Ok(Beside::Came(Step::Ran { r, upto, .. })) => {
                    assert!(r.is_ok(), "{q}");
                    upto
                }
                _ => panic!("not a small one: {q}"),
            }
        };
        // The way it is done is chosen when it first runs.
        assert_eq!(one(&mut a, "UPDATE waits_own SET n = n + 1 WHERE id = 1"), "ok");
        // Alone, it is all that is written.
        assert_eq!(upto(91, "UPDATE waits_own SET n = n + 1 WHERE id = 1"), g.written());
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|x| {
            x.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    assert!(upto(92, "UPDATE waits_own SET n = n + 1 WHERE id = 2") > 0);
                }
            });
            // Let go of however this ends, so that a failure isn't a hang.
            struct Stops<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for Stops<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _stops = Stops(&stop);
            let (from, mut met, mut commits) = (Instant::now(), 0, 0);
            while met < 200 || commits < 200 {
                assert!(from.elapsed().as_secs() < 60, "others wrote during {met} changes only");
                assert_eq!(upto(91, "BEGIN"), 0);
                for _ in 0..4 {
                    let before = g.written();
                    assert_eq!(upto(91, "UPDATE waits_own SET n = n + 1 WHERE id = 1"), 0, "it waits for what others wrote");
                    met += u32::from(g.written() > before);
                }
                let before = g.written();
                let own = upto(91, "COMMIT");
                assert!(own > before && own <= g.written(), "its own entry ends at {own}, the log was {before} long");
                commits += 1;
                if commits % 50 == 0 {
                    g.wait(own).unwrap();
                    assert!(g.synced() >= own);
                }
            }
        });
        // A commit of nothing waits for nothing, nor for what this thread
        // wrote before with the database to itself.
        let (stmt, before) = (sql::parse("CREATE TABLE u (n INT)").unwrap().remove(0), g.written());
        base.db.alone().unwrap().run_as(91, stmt, false).unwrap();
        assert!(g.written() > before);
        assert_eq!(upto(91, "BEGIN"), 0, "it waits for what an earlier statement wrote");
        assert_eq!(upto(91, "COMMIT"), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A statement that was sent in is answered only once what it wrote is
    /// synced, as one run at once is.
    #[test]
    fn a_statement_sent_in_is_answered_once_it_is_synced() {
        let dir = std::env::temp_dir().join(format!("beenga-sent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let disk = crate::log::Disk::open(&dir.join("data"), crate::log::Flush::System).unwrap();
        let mut s = Server::new(Db::open_on(Box::new(disk)).unwrap().0, None, None);
        assert!(s.group_commit());
        let g = Arc::clone(s.main_base().group.as_ref().unwrap());
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        for ends in [false, true] {
            if ends {
                for q in ["BEGIN", "INSERT INTO t (n) VALUES (2)"] {
                    assert_eq!(one(&mut a, q), "ok");
                }
            }
            let before = g.written();
            let out = sent_in(&mut a, if ends { "COMMIT" } else { "INSERT INTO t (n) VALUES (1)" }, ends);
            assert_eq!(out[4], 0, "an OK packet");
            assert!(g.written() > before);
            assert!(g.synced() >= g.written(), "ends {ends}: answered with {} bytes written and {} synced", g.written(), g.synced());
        }
        assert_eq!(one(&mut a, "SELECT n FROM t"), "1,2");
        drop(a);
        drop(s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A COMMIT that was sent in and waited too long leaves its transaction
    /// open: the client is told 1205, and its ROLLBACK lets the row go. One
    /// that went through leaves none.
    #[test]
    fn a_commit_sent_in_that_waits_too_long_can_be_rolled_back() {
        let mut s = Server::new(Db::in_memory(), None, None);
        s.lock_wait = Duration::from_millis(200);
        let (mut a, mut b) = (session(&s), session(&s));
        b.conn_id = 2;
        let add = "UPDATE t SET n = n + 1 WHERE id = 1";
        for q in ["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (0)", add, add] {
            assert_eq!(one(&mut a, q), "ok");
        }
        for x in [&mut b, &mut a] {
            assert_eq!(one(x, "BEGIN"), "ok");
            assert_eq!(one(x, add), "ok");
        }
        // It reads what it added to, which takes the row for it.
        assert_eq!(one(&mut b, "SELECT n FROM t WHERE id = 1"), "3");
        let out = sent_in(&mut a, "COMMIT", true);
        assert_eq!((out[4], u16::from_le_bytes([out[5], out[6]])), (0xff, 1205));
        assert!(a.open, "the transaction is still open");
        assert_eq!(one(&mut a, "ROLLBACK"), "ok");
        assert_eq!(one(&mut b, "COMMIT"), "ok");
        assert_eq!(one(&mut b, "UPDATE t SET n = n * 10 WHERE id = 1"), "ok", "nothing of the first still has the row");
        assert_eq!(one(&mut a, "SELECT n FROM t"), "30");
        for q in ["BEGIN", "INSERT INTO t (n) VALUES (5)"] {
            assert_eq!(one(&mut a, q), "ok");
        }
        assert_eq!(sent_in(&mut a, "COMMIT", true)[4], 0);
        assert!(!a.open);
        assert_eq!(one(&mut b, "SELECT n FROM t"), "30,5");
    }

    /// A connection hears its change is done only once the log on disk has it.
    #[test]
    fn a_change_is_answered_once_its_log_entry_is_synced() {
        let dir = std::env::temp_dir().join(format!("beenga-line-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("d.data"), crate::log::Flush::System).unwrap().0;
        let base = Base::new("beenga", db, true);
        let rights = Arc::new(Rights::all());
        let run = |conn: Conn, q: &str| base.run_waiting(Duration::from_secs(5), How { key_checks: true, keeps_zero: false }, conn, sql::parse(q).unwrap().remove(0), None, false, false, &rights).map(|_| ()).map_err(|f| f.2).unwrap();
        run(1, "CREATE TABLE t (n INT)");
        let g = base.group.as_ref().expect("a file has a group");
        assert_eq!(g.synced(), g.written());
        for i in 0..20 {
            let before = g.written();
            run(1, &format!("INSERT INTO t (n) VALUES ({i})"));
            assert!(g.written() > before);
            assert_eq!(g.synced(), g.written(), "answered before its entry was synced");
        }
        // Many at once: what each wrote is synced by the time it hears.
        std::thread::scope(|sc| {
            for c in 0..8u64 {
                let (run, base) = (&run, &base);
                sc.spawn(move || {
                    for i in 0..50 {
                        run(c + 1, &format!("INSERT INTO t (n) VALUES ({})", c * 1000 + i));
                        // Its own entry is under what is synced now, so a copy of the file up to there has it.
                        let g = base.group.as_ref().unwrap();
                        assert!(g.synced() > 0);
                    }
                });
            }
        });
        assert_eq!(g.synced(), g.written());
        drop(base);
        let mut db = Db::open(&dir.join("d.data"), crate::log::Flush::System).unwrap().0;
        assert_eq!(db.execute("SELECT COUNT(*) FROM t").unwrap().rows()[0][0], Value::Int(420));
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn information_schema_answers_with_the_tables_there_are() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50) NOT NULL UNIQUE)"), "ok");
        assert_eq!(one(&mut a, "CREATE TABLE posts (id INT AUTO_INCREMENT PRIMARY KEY, users_id INT NOT NULL REFERENCES users(id) ON DELETE CASCADE, title TEXT, KEY by_title (title))"), "ok");
        assert_eq!(one(&mut a, "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1"), "posts,users");
        assert_eq!(
            one(&mut a, "SELECT COLUMN_NAME, COLUMN_KEY, DATA_TYPE, IS_NULLABLE FROM information_schema.columns WHERE table_name = 'posts' ORDER BY ORDINAL_POSITION"),
            "id|PRI|bigint|NO,users_id|MUL|bigint|NO,title|MUL|text|YES"
        );
        assert_eq!(one(&mut a, "SELECT INDEX_NAME, NON_UNIQUE FROM information_schema.STATISTICS WHERE TABLE_NAME = 'users' ORDER BY 1"), "PRIMARY|0,email|0");
        assert_eq!(
            one(&mut a, "SELECT k.COLUMN_NAME, k.REFERENCED_TABLE_NAME, r.DELETE_RULE FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_NAME = k.CONSTRAINT_NAME WHERE k.TABLE_NAME = 'posts'"),
            "users_id|users|CASCADE"
        );
        assert_eq!(one(&mut a, "SELECT SCHEMA_NAME FROM `information_schema`.`schemata`"), "information_schema,beenga");
        // Headers as MySQL 8 gives them: capitals unless an alias says otherwise.
        assert_eq!(heads(&mut a, "select table_name, table_name as table_name, table_rows AS Rows_Here from information_schema.tables"), ["TABLE_NAME", "table_name", "Rows_Here"]);
        assert_eq!(heads(&mut a, "SELECT COUNT(*) AS Total, MAX(Email) FROM users"), ["Total", "MAX(Email)"]);
        // SHOW COLUMNS marks keys the same way.
        assert_eq!(one(&mut a, "SHOW COLUMNS FROM users"), "id|BIGINT UNSIGNED|NO|PRI|NULL|,email|VARCHAR(50)|NO|UNI|NULL|");
        // A catalogue table not kept here has no rows; nothing there can be changed.
        assert_eq!(one(&mut a, "SELECT * FROM information_schema.innodb_trx"), "");
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM information_schema.innodb_trx"), "0");
        assert_eq!(one(&mut a, "SELECT COUNT(*) AS n, MAX(trx_id) FROM information_schema.innodb_trx x WHERE x.trx_state = 'RUNNING'"), "0|NULL");
        assert_eq!(one(&mut a, "SELECT t.table_name FROM information_schema.tables t LEFT JOIN information_schema.table_constraints_extensions e ON e.constraint_name = t.table_name ORDER BY 1"), "posts,users");
        // Names as declared, and foreign keys by the names they were given.
        assert_eq!(one(&mut a, "CREATE TABLE Likes (`postId` INT NOT NULL, `givenAt` DATE, CONSTRAINT `Likes_postId_fkey` FOREIGN KEY (`postId`) REFERENCES posts(id) ON DELETE CASCADE, KEY (`givenAt`))"), "ok");
        assert_eq!(one(&mut a, "SELECT column_name FROM information_schema.columns WHERE table_name = 'likes' ORDER BY ordinal_position"), "id,postId,givenAt,users_id");
        assert_eq!(one(&mut a, "SELECT constraint_name, column_name FROM information_schema.key_column_usage WHERE table_name = 'likes' AND referenced_table_name IS NOT NULL"), "Likes_postId_fkey|postId");
        assert_eq!(heads(&mut a, "SELECT * FROM likes"), ["id", "postId", "givenAt", "users_id"]);
        assert_eq!(one(&mut a, "DROP TABLE likes"), "ok");
        // What mysqldump sends around its tables: key checks off, for this connection only, and on again.
        assert_eq!(one(&mut a, "CREATE TABLE node (id INT PRIMARY KEY, up INT, FOREIGN KEY (up) REFERENCES node(id))"), "ok");
        assert!(one(&mut a, "INSERT INTO node VALUES (1, 2)").starts_with("E1452"));
        assert_eq!(one(&mut a, "/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;"), "ok");
        assert_eq!(one(&mut a, "LOCK TABLES `node` WRITE"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO node VALUES (1, 2), (2, NULL)"), "ok");
        assert_eq!(one(&mut a, "UNLOCK TABLES"), "ok");
        let mut b = session(&s);
        b.conn_id = 7;
        assert!(one(&mut b, "INSERT INTO node VALUES (3, 9)").starts_with("E1452"));
        assert_eq!(one(&mut a, "/*!40014 SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS */"), "ok");
        assert!(one(&mut a, "INSERT INTO node VALUES (3, 9)").starts_with("E1452"));
        assert!(one(&mut a, "DELETE FROM node WHERE id = 2").starts_with("E1451"));
        assert!(one(&mut a, "DELETE FROM information_schema.tables").starts_with("E1044"));
        // An account sees only the tables it may read.
        let mut limited = session(&s);
        limited.rights = Arc::new(Rights::parse("read=users").unwrap());
        assert_eq!(one(&mut limited, "SELECT TABLE_NAME FROM information_schema.TABLES"), "users");
    }

    /// Every result of a statement, each as lines; "ok n" for one that gives no rows.
    fn all(sess: &mut Session, q: &str) -> Vec<String> {
        fn flat(a: Answer, out: &mut Vec<String>) {
            match a {
                Answer::Many(l) => l.into_iter().for_each(|x| flat(x, out)),
                Answer::Rows { rows, .. } => out.push(rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(",")),
                Answer::Done { affected, .. } => out.push(format!("ok {affected}")),
                Answer::Bytes(rows) => out.push(format!("{} rows sent", rows.len())),
            }
        }
        let mut out = Vec::new();
        match sess.query(q) {
            Ok(a) => flat(a, &mut out),
            Err(Fail(code, state, m)) => out.push(format!("E{code} {state} {m}")),
        }
        out
    }

    /// A statement sent as text runs through the plan kept for its shape:
    /// the second and later ones of a shape make no plan of their own.
    /// The columns the answer to a PREPARE says, and how many placeholders.
    fn prepared(a: &mut Session, q: &str) -> (Vec<String>, u16) {
        let mut body = vec![0x16];
        body.extend(q.as_bytes());
        let mut out = Vec::new();
        assert!(a.answer(&body, &mut out));
        let (mut packets, mut at) = (Vec::new(), 0);
        while at < out.len() {
            let n = u32::from_le_bytes([out[at], out[at + 1], out[at + 2], 0]) as usize;
            packets.push(out[at + 4..at + 4 + n].to_vec());
            at += 4 + n;
        }
        assert_eq!(packets[0][0], 0, "{q}: {}", String::from_utf8_lossy(&packets[0]));
        let two = |i: usize| u16::from_le_bytes([packets[0][i], packets[0][i + 1]]);
        let (columns, params) = (two(5), two(7));
        // Each list there is comes with an end of its own.
        let lists = [params, columns].iter().map(|n| if *n > 0 { *n as usize + 1 } else { 0 }).sum::<usize>();
        assert_eq!(packets.len(), 1 + lists, "{q}");
        let first = if params > 0 { 2 + params as usize } else { 1 };
        let name = |p: &Vec<u8>| {
            // catalog, schema, table, original table, then the name.
            let mut i = 0;
            for _ in 0..4 {
                i += 1 + p[i] as usize;
            }
            String::from_utf8_lossy(&p[i + 1..i + 1 + p[i] as usize]).to_string()
        };
        ((0..columns as usize).map(|i| name(&packets[first + i])).collect(), params)
    }

    #[test]
    fn a_prepared_select_says_its_columns_and_nothing_else_does() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT, name VARCHAR(9))"), "ok");
        for (q, columns, params) in [
            ("SELECT name FROM t WHERE id = ?", vec!["name"], 1),
            ("SELECT id, n AS N2, ? + n, COUNT(*) FROM t WHERE id BETWEEN ? AND ? GROUP BY id, n LIMIT ?", vec!["id", "N2", "? + n", "COUNT(*)"], 4),
            ("SELECT * FROM t", vec!["id", "n", "name"], 0),
            ("SELECT id FROM t WHERE n = ? FOR UPDATE", vec!["id"], 1),
            ("UPDATE t SET n = ? WHERE id = ?", vec![], 2),
            ("DELETE FROM t", vec![], 0),
            // What is wrong is said when it runs.
            ("SELECT nothing FROM t", vec![], 0),
            ("SELECT id FROM missing WHERE id = ?", vec![], 1),
        ] {
            let (c, p) = prepared(&mut a, q);
            assert_eq!((c.len(), p), (columns.len(), params), "{q}: {c:?}");
            for (x, y) in c.iter().zip(&columns) {
                assert!(x == y || y.contains('?'), "{q}: {c:?}");
            }
        }
        // An account that may not read a table isn't told what is in it.
        a.rights = Arc::new(Rights { read: Some(Default::default()), ..Rights::clone(&a.rights) });
        assert_eq!(prepared(&mut a, "SELECT * FROM t"), (vec![], 0));
    }

    #[test]
    fn zero_for_an_id_is_the_next_one_unless_the_client_says_not() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, n INT)"), "ok");
        for q in ["INSERT INTO t (id, n) VALUES (0, 1), (7, 2), ('0', 3)", "INSERT INTO t VALUES (0, 4)", "INSERT INTO t (n) VALUES (5)"] {
            assert_eq!(one(&mut a, q), "ok");
        }
        assert_eq!(one(&mut a, "SELECT GROUP_CONCAT(CONCAT(id, ':', n) ORDER BY id) FROM t"), "1:1,7:2,8:3,9:4,10:5");
        // As mysqldump writes it: a row whose id is 0 must not come back as another.
        for off in ["/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;", "SET SESSION sql_mode = 'STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO'"] {
            one(&mut a, off);
            assert_eq!(one(&mut a, "INSERT INTO t (id, n) VALUES (0, 6)"), "E1105 id must be 1 or more", "{off}");
            // Another connection has its own.
            let mut b = session(&s);
            b.conn_id += 100;
            assert_eq!(one(&mut b, "INSERT INTO t (id, n) VALUES (0, 6)"), "ok");
            one(&mut a, "/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;");
            assert_eq!(one(&mut a, "INSERT INTO t (id, n) VALUES (0, 7)"), "ok", "{off}");
        }
        // Everywhere else 0 is no row's id.
        assert_eq!(one(&mut a, "CREATE TABLE u IN t (n INT)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO u (t_id, n) VALUES (0, 1)"), "E1105 t_id must be 1 or more");
    }

    /// Both are each connection's own: one that sets them back, or goes, changes
    /// nothing for another that has them too.
    #[test]
    fn what_a_connection_has_set_stays_when_another_sets_it_back() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut all: Vec<Session> = (0..3).map(|n| { let mut x = session(&s); x.conn_id = 50 + n; x }).collect();
        assert_eq!(one(&mut all[2], "CREATE TABLE t (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, up INT, FOREIGN KEY (up) REFERENCES t(id))"), "ok");
        let is = |x: &mut Session, id: u32, set: bool| {
            let zero = one(x, "INSERT INTO t (id, up) VALUES (0, NULL)");
            let key = one(x, &format!("INSERT INTO t (id, up) VALUES ({id}, {})", id + 1));
            assert_eq!((zero.starts_with("E1105"), zero == "ok"), (set, !set), "{zero}");
            assert_eq!((key == "ok", key.starts_with("E1452")), (set, !set), "{key}");
        };
        for a in [0, 1] {
            one(&mut all[a], "SET FOREIGN_KEY_CHECKS = 0");
            one(&mut all[a], "SET sql_mode = 'NO_AUTO_VALUE_ON_ZERO'");
        }
        (0..3).for_each(|i| is(&mut all[i], 1000 + 10 * i as u32, i < 2));
        one(&mut all[0], "SET FOREIGN_KEY_CHECKS = 1");
        one(&mut all[0], "SET sql_mode = ''");
        (0..3).for_each(|i| is(&mut all[i], 2000 + 10 * i as u32, i == 1));
        all[1].close();
        (0..3).for_each(|i| is(&mut all[i], 3000 + 10 * i as u32, false));
    }

    #[test]
    fn statements_sent_as_text_use_the_plan_kept_for_their_shape() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20), points INT DEFAULT 0)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO users (name, points) VALUES ('ann', 10), ('bo', 20), ('cy', 30)"), "ok");
        let plans = |a: &Session| a.base.db.read().unwrap().kept_plans();
        assert_eq!(plans(&a), (0, 0));
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = 1"), "ann");
        assert_eq!(plans(&a), (1, 0));
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = 3"), "cy");
        assert_eq!(plans(&a), (1, 0));
        // With FOR UPDATE taken off, the text ends in a space: a shape of its own.
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = 2 FOR UPDATE"), "bo");
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = 3 FOR UPDATE"), "cy");
        assert_eq!(plans(&a), (2, 0));
        assert_eq!(one(&mut a, "UPDATE users SET points = points + 5 WHERE id = 2"), "ok");
        assert_eq!(one(&mut a, "UPDATE users SET points = points + 7 WHERE id = 3"), "ok");
        assert_eq!(plans(&a), (3, 0));
        assert_eq!(one(&mut a, "SELECT points FROM users WHERE name = 'bo'"), "25");
        assert_eq!(one(&mut a, "SELECT points FROM users WHERE name = 'cy'"), "37");
        assert_eq!(one(&mut a, "DELETE FROM users WHERE id = 1"), "ok");
        assert_eq!(one(&mut a, "DELETE FROM users WHERE id = 2"), "ok");
        assert_eq!(plans(&a), (5, 0));
        // A statement with a variable has no shape, and runs with the variable's value each time.
        assert_eq!(one(&mut a, "SET @who = 3"), "ok");
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = @who"), "cy");
        assert_eq!(one(&mut a, "SET @who = 4"), "ok");
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = @who"), "");
        assert_eq!(plans(&a), (5, 0));
    }

    /// A prepared statement keeps its plan from one run to the next, one for
    /// each set of kinds its values come in, and gives what the same
    /// statement gives with its values written in.
    #[test]
    fn a_prepared_statement_keeps_its_plan() {
        // The second runs the same statements, each planned by itself.
        let (s, plain) = (Server::new(Db::in_memory(), None, None), Server::new(Db::in_memory(), None, None));
        let (mut a, mut b) = (session(&s), session(&plain));
        let look = "SELECT id, name, points, price FROM users ORDER BY id";
        for x in [&mut a, &mut b] {
            assert_eq!(one(x, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20), points INT, price DECIMAL(8,3))"), "ok");
            assert_eq!(one(x, "INSERT INTO users (name, points, price) VALUES ('ann', 10, 1.255), ('bo', 20, 2.5), ('cy', NULL, NULL)"), "ok");
            one(x, look);
        }
        let plans = |a: &Session| a.base.db.read().unwrap().kept_plans();
        let (i, t, f) = (Value::Int, |s: &str| Value::Text(s.into()), Value::Double);
        let cases: Vec<(&str, usize, Vec<Vec<Value>>)> = vec![
            ("SELECT name FROM users WHERE id = ?", 4, vec![vec![i(1)], vec![i(3)], vec![f(2.0)], vec![t("2")], vec![Value::Null], vec![i(9)], vec![f(1.0)]]),
            ("SELECT name FROM users WHERE points > ? ORDER BY id LIMIT ? OFFSET ?", 1, vec![vec![i(0), i(1), i(0)], vec![i(0), i(1), i(1)], vec![i(15), i(5), i(0)]]),
            ("UPDATE users SET points = points + ? WHERE name = ?", 1, vec![vec![i(1), t("ann")], vec![i(5), t("bo")], vec![i(-3), t("ann")]]),
            ("DELETE FROM users WHERE id = ?", 1, vec![vec![i(9)], vec![i(3)]]),
            // Its digits are read by the planner: planned each time.
            ("SELECT id FROM users WHERE CONCAT(IF(id = 9, 1, ROUND(price, ?)) + 0) LIKE '%.%' ORDER BY id", 0, vec![vec![i(0)], vec![i(2)], vec![i(1)]]),
            ("INSERT INTO users (name, points) VALUES (?, ?)", 0, vec![vec![t("di"), i(1)], vec![t("ed"), Value::Null]]),
        ];
        let rows = |r: Result<Answer, Fail>| match r {
            Ok(Answer::Rows { rows, .. }) => format!("{rows:?}"),
            Ok(Answer::Done { affected, .. }) => format!("done {affected}"),
            Ok(Answer::Many(_) | Answer::Bytes(_)) => "many".into(),
            Err(Fail(n, _, m)) => format!("E{n} {m}"),
        };
        for (text, kept, runs) in cases {
            let before = plans(&a).0;
            let (stmt, params) = sql::parse_prepared(text).unwrap();
            let p = Prepared { stmt, params, types: Vec::new(), locking: false, info: false, own: Default::default(), text: "".into() };
            for values in runs {
                let (stmt, fill) = p.with(values.clone()).unwrap();
                assert_eq!(fill.is_some(), kept > 0, "{text}");
                let got = rows(a.statement(stmt.clone(), false, fill.map(Arc::new)));
                let want = rows(b.statement(stmt, false, None));
                assert_eq!(got, want, "{text} with {values:?}");
                assert_eq!(all(&mut a, look), all(&mut b, look), "after {text} with {values:?}");
            }
            assert_eq!(plans(&a), (before + kept, 0), "{text}");
        }
        // One read from the catalogue keeps none.
        let (stmt, params) = sql::parse_prepared("SELECT name FROM users WHERE id = ?").unwrap();
        let p = Prepared { stmt, params, types: Vec::new(), locking: false, info: true, own: Default::default(), text: "".into() };
        assert!(p.with(vec![i(1)]).unwrap().1.is_none());
    }

    #[test]
    fn procedures_and_variables_through_a_connection() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        let here = a.base.name.clone();
        assert_eq!(one(&mut a, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20), points INT DEFAULT 0)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO users (name, points) VALUES ('ann', 10), ('bo', 20)"), "ok");
        // As the mysql client sends one from a dump: a definer, the database before each table, `;` inside.
        let made = format!(
            "CREATE DEFINER=\"app\"@\"%\" PROCEDURE \"give\"(IN uid INT, IN n INT, OUT total INT)\nBEGIN\n  update {here}.users set points = points + n where id = uid;\n  select points into total from {here}.users where id = uid;\n  select name, points from {here}.users order by id;\n  select 'done' as res;\nEND"
        );
        assert_eq!(one(&mut a, &made), "ok");
        // The rows of each SELECT, in order, then an OK with the rows the last change touched.
        assert_eq!(all(&mut a, "CALL give(1, 5, @t)"), ["ann|15,bo|20", "done", "ok 1"]);
        assert_eq!(one(&mut a, "SELECT @t, @t + 1, @nothing"), "15|16|NULL");
        assert_eq!(all(&mut a, &format!("call {here}.give(2, 1, @t)"))[0], "ann|15,bo|21");
        assert_eq!(one(&mut a, "SET @a = 2, @b := (SELECT MAX(points) FROM users)"), "ok");
        assert_eq!(one(&mut a, "SELECT name FROM users WHERE id = @a AND points = @b"), "bo");
        assert_eq!(one(&mut a, "SELECT @run := @a + points FROM users ORDER BY id"), "17,23");
        assert_eq!(one(&mut a, "SELECT @run"), "23");
        // Variables belong to one connection.
        let mut b = session(&s);
        b.conn_id = 2;
        assert_eq!(one(&mut b, "SELECT @a"), "NULL");
        assert_eq!(one(&mut b, "SHOW PROCEDURE STATUS").split('|').nth(1), Some("give"));
        assert!(one(&mut b, "SHOW CREATE PROCEDURE give").contains("update users set points"), "the database's name is taken out of the body");
        // A prepared CALL takes its values the same way.
        let (stmt, n) = sql::parse_prepared("CALL give(?, ?, @t)").unwrap();
        assert_eq!(n, 2);
        let bound = sql::bind(&stmt, &[Value::Int(1), Value::Int(100)]).unwrap();
        assert!(matches!(b.statement(bound, false, None), Ok(Answer::Many(l)) if l.len() == 3));
        assert_eq!(one(&mut b, "SELECT @t"), "115");
        // In a transaction the procedure's changes are the transaction's.
        assert_eq!(one(&mut a, "BEGIN"), "ok");
        assert_eq!(all(&mut a, "CALL give(2, 1000, @t)")[0], "ann|115,bo|1021");
        assert_eq!(one(&mut a, "ROLLBACK"), "ok");
        assert_eq!(one(&mut a, "SELECT points FROM users WHERE id = 2"), "21");
        // An account that may not write the table can't write it through a procedure.
        let mut limited = session(&s);
        limited.conn_id = 3;
        limited.rights = Arc::new(Rights::parse("read=users").unwrap());
        assert!(all(&mut limited, "CALL give(1, 1, @t)")[0].starts_with("E1142"));
        assert!(one(&mut limited, "CREATE PROCEDURE p() BEGIN SELECT 1; END").starts_with("E1142"));
        assert_eq!(one(&mut a, "SELECT points FROM users WHERE id = 1"), "115");
        // MySQL's numbers for what isn't there.
        assert!(all(&mut a, "CALL nothing()")[0].starts_with("E1305 42000"));
        assert!(all(&mut a, "CALL give(1)")[0].starts_with("E1318 42000"));
        assert!(all(&mut a, "SELECT nope FROM users")[0].starts_with("E1054 42S22"));
        assert!(all(&mut a, "SELECT u.nope FROM users u")[0].starts_with("E1054 42S22"));
        assert!(all(&mut a, "INSERT INTO users (nope) VALUES (1)")[0].starts_with("E1054 42S22"));
        assert!(all(&mut a, "SELECT * FROM nope")[0].starts_with("E1146 42S02"));
        assert_eq!(one(&mut a, "DROP PROCEDURE give"), "ok");
        assert_eq!(one(&mut a, "DROP PROCEDURE IF EXISTS give"), "ok");
        assert_eq!(one(&mut a, "SHOW PROCEDURE STATUS"), "");
        // CREATE DATABASE still goes where it went.
        assert_eq!(one(&mut a, "CREATE DATABASE IF NOT EXISTS other"), "ok");
    }

    #[test]
    fn keys_refuse_with_mysqls_error_numbers() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50) NOT NULL UNIQUE)"), "ok");
        assert_eq!(one(&mut a, "CREATE TABLE posts (id INT AUTO_INCREMENT PRIMARY KEY, author_id INT NOT NULL REFERENCES users(id))"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO users (email) VALUES ('a@x')"), "ok");
        assert!(one(&mut a, "INSERT INTO users (email) VALUES ('a@x')").starts_with("E1062 Duplicate entry 'a@x' for key 'users.email'"));
        assert!(one(&mut a, "INSERT INTO posts (author_id) VALUES (5)").starts_with("E1452"));
        assert_eq!(one(&mut a, "INSERT INTO posts (author_id) VALUES (1)"), "ok");
        assert!(one(&mut a, "DELETE FROM users").starts_with("E1451"));
        match a.query("INSERT INTO users (email) VALUES ('a@x')") {
            Err(Fail(_, state, _)) => assert_eq!(state, "23000"),
            _ => panic!("accepted"),
        }
    }

    #[test]
    fn a_table_change_commits_the_open_transaction_first_as_mysql_does() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        assert_eq!(one(&mut a, "BEGIN"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (n) VALUES (1)"), "ok");
        assert_eq!(one(&mut a, "ALTER TABLE t ADD m INT"), "ok");
        assert_eq!(one(&mut a, "ROLLBACK"), "ok");
        assert_eq!(one(&mut a, "SELECT n, m FROM t"), "1|NULL");
        // With autocommit off too; TRUNCATE is not undone by ROLLBACK.
        assert_eq!(one(&mut a, "SET autocommit = 0"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (n) VALUES (2)"), "ok");
        assert_eq!(one(&mut a, "RENAME TABLE t TO u"), "ok");
        assert_eq!(one(&mut a, "TRUNCATE u"), "ok");
        assert_eq!(one(&mut a, "ROLLBACK"), "ok");
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM u"), "0");
        // Changing a table needs every right.
        let mut limited = session(&s);
        limited.rights = Arc::new(Rights::parse("read=u;write=u").unwrap());
        assert!(one(&mut limited, "ALTER TABLE u ADD k INT").starts_with("E1142"));
        assert!(one(&mut limited, "RENAME TABLE u TO v").starts_with("E1142"));
        assert_eq!(one(&mut limited, "TRUNCATE u"), "ok");
    }

    /// An account kept to one database: it lands there (made at first login),
    /// has every right there, and can't use, see, make or drop another.
    #[test]
    fn an_account_kept_to_one_database_stays_in_it() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut root = session(&s);
        assert_eq!(one(&mut root, "CREATE TABLE secret (n INT)"), "ok");
        assert_eq!(one(&mut root, "INSERT INTO secret (n) VALUES (7)"), "ok");
        assert_eq!(one(&mut root, "CREATE DATABASE other"), "ok");
        let r = Arc::new(Rights::parse("db=ann_db").unwrap());
        // Landing: no name, its own name in any case; another name is refused, the main one too.
        for named in [None, Some("ann_db"), Some("ANN_DB")] {
            assert_eq!(s.landing(&r, "ann", named).ok().map(|b| b.name.clone()).as_deref(), Some("ann_db"), "{named:?}");
        }
        for named in ["beenga", "other", "information_schema", "nothere"] {
            assert!(matches!(s.landing(&r, "ann", Some(named)), Err(Fail(1044, ..))), "{named}");
        }
        // An account with no home lands where it always did.
        assert_eq!(s.landing(&Rights::all(), "root", None).ok().unwrap().name, "beenga");
        assert_eq!(s.landing(&Rights::all(), "root", Some("other")).ok().unwrap().name, "other");
        assert!(matches!(s.landing(&Rights::all(), "root", Some("nothere")), Err(Fail(1049, ..))));

        let mut ann = session(&s);
        ann.base = s.landing(&r, "ann", None).ok().unwrap();
        ann.rights = Arc::clone(&r);
        ann.user = "ann".into();
        ann.conn_id = 2;
        assert_eq!(one(&mut ann, "SELECT DATABASE()"), "ann_db");
        // Every right inside: tables, rows, indexes, procedures.
        assert_eq!(one(&mut ann, "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, n INT)"), "ok");
        assert_eq!(one(&mut ann, "INSERT INTO t (n) VALUES (1), (2)"), "ok");
        assert_eq!(one(&mut ann, "CREATE INDEX t_n ON t (n)"), "ok");
        assert_eq!(one(&mut ann, "SELECT COUNT(*) FROM t"), "2");
        assert_eq!(one(&mut ann, "ALTER TABLE t ADD COLUMN m INT"), "ok");
        // Nothing outside. The main database has a table `secret`; this one doesn't.
        for q in ["USE beenga", "USE other", "USE information_schema", "USE nothere", "CREATE DATABASE mine", "CREATE DATABASE IF NOT EXISTS ann_db", "DROP DATABASE other", "DROP DATABASE ann_db", "DROP DATABASE IF EXISTS nothere"] {
            assert!(one(&mut ann, q).starts_with("E1044"), "{q}: {}", one(&mut ann, q));
            assert_eq!(one(&mut ann, "SELECT DATABASE()"), "ann_db", "after {q}");
        }
        assert!(matches!(ann.use_base("other"), Err(Fail(1044, ..))));
        assert_eq!(one(&mut ann, "USE ann_db"), "ok");
        assert_eq!(one(&mut ann, "USE Ann_Db"), "ok");
        assert_eq!(one(&mut ann, "SHOW DATABASES"), "information_schema,ann_db");
        assert_eq!(one(&mut ann, "SELECT schema_name FROM information_schema.schemata ORDER BY 1"), "ann_db,information_schema");
        assert_eq!(one(&mut ann, "SELECT table_schema, table_name FROM information_schema.tables"), "ann_db|t");
        assert_eq!(one(&mut ann, "SHOW TABLES"), "t");
        for q in ["SELECT * FROM secret", "SELECT * FROM beenga.secret", "INSERT INTO beenga.secret (n) VALUES (1)", "UPDATE beenga.secret SET n = 0", "DELETE FROM beenga.secret", "DROP TABLE beenga.secret", "SELECT (SELECT MAX(n) FROM beenga.secret)"] {
            let got = one(&mut ann, q);
            assert!(got.starts_with('E'), "{q}: {got}");
        }
        assert_eq!(one(&mut root, "SELECT n FROM secret"), "7");
        assert_eq!(one(&mut root, "SHOW DATABASES"), "information_schema,ann_db,beenga,other");
        assert_eq!(one(&mut ann, "SHOW GRANTS"), "db=ann_db");

        // Kept to a database and to some tables in it: no making or dropping tables.
        let mut bob = session(&s);
        bob.rights = Arc::new(Rights::parse("db=ann_db;read=t").unwrap());
        bob.base = s.landing(&bob.rights, "bob", None).ok().unwrap();
        assert_eq!(one(&mut bob, "SELECT COUNT(*) FROM t"), "2");
        assert!(one(&mut bob, "INSERT INTO t (n) VALUES (3)").starts_with("E1142"));
        assert!(one(&mut bob, "CREATE TABLE u (n INT)").starts_with("E1142"));
        assert!(one(&mut bob, "USE beenga").starts_with("E1044"));
        assert_eq!(one(&mut bob, "SHOW GRANTS"), "db=ann_db;read=t");
    }

    #[test]
    fn rights_with_a_home_are_read_and_written_the_same() {
        for (text, home, full) in [("db=a", Some("a"), true), ("db=a_1;read=t", Some("a_1"), false), ("db=a;read=*;write=t,u", Some("a"), false), ("all", None, true), ("read=t", None, false)] {
            let r = Rights::parse(text).unwrap();
            assert_eq!((r.home.as_deref(), r.full(), r.text()), (home, full, text.to_string()), "{text}");
            assert_eq!(r.is_all(), text == "all");
        }
        // Every right on every table, in one database: the short form.
        assert_eq!(Rights::parse("db=a;read=*;write=*").unwrap().text(), "db=a");
        for bad in ["db=", "db=A", "db=1a", "db=a b", "db=a;", "db=mysql", "db=information_schema", "read=t;db=a", "db=a;db=b", "db=a;all", &format!("db={}", "a".repeat(65))] {
            assert!(Rights::parse(bad).is_err(), "{bad}");
        }
        assert!(Rights::parse(&format!("db={}", "a".repeat(64))).is_ok());
    }

    /// SHOW USAGE: what the size limit counts, for the session's database.
    #[test]
    fn show_usage_gives_the_bytes_counted_and_the_limit() {
        let mut db = Db::in_memory();
        db.set_size_limit(Some(3 << 20));
        let s = Server::new(db, None, None);
        let mut a = session(&s);
        assert_eq!(one(&mut a, "SHOW USAGE"), "beenga|0.00|3.00|0|3145728");
        assert_eq!(one(&mut a, "CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, body TEXT)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (body) VALUES (REPEAT('x', 1048576))"), "ok");
        let used = |a: &mut Session| one(a, "SHOW USAGE").split('|').nth(3).unwrap().parse::<u64>().unwrap();
        let one_row = used(&mut a);
        assert!((1048576..1048576 + 200).contains(&one_row), "{one_row}");
        assert!(one(&mut a, "SHOW USAGE").starts_with("beenga|1.00|3.00|"));
        assert_eq!(one(&mut a, "INSERT INTO t (body) VALUES (REPEAT('y', 1048576))"), "ok");
        assert_eq!(used(&mut a), 2 * one_row);
        // A write past the limit is refused and the count stays.
        assert!(one(&mut a, "INSERT INTO t (body) VALUES (REPEAT('z', 1048576))").starts_with("E1114"));
        assert_eq!(used(&mut a), 2 * one_row);
        assert_eq!(one(&mut a, "DELETE FROM t WHERE id = 1"), "ok");
        assert_eq!(used(&mut a), one_row);
        // A database with no limit keeps no count.
        let s = Server::new(Db::in_memory(), None, None);
        assert_eq!(one(&mut session(&s), "SHOW USAGE"), "beenga|NULL|NULL|NULL|NULL");
    }

    /// Connections are counted for each account and in all, and counted out when they end.
    #[test]
    fn connections_are_limited_for_an_account_and_in_all() {
        let mut s = Server::new(Db::in_memory(), None, None);
        // No limits: any number.
        let free: Vec<_> = (0..50).map(|_| s.admit("ann").ok().unwrap()).collect();
        drop(free);
        assert!(s.conns.lock().unwrap().is_empty());
        s.max_account_conns = Some(2);
        s.max_conns = Some(5);
        let a1 = s.admit("ann").ok().unwrap();
        let _a2 = s.admit("ann").ok().unwrap();
        assert!(matches!(s.admit("ann"), Err(Fail(1203, ..))));
        // Another account isn't held back by ann's two.
        let _b1 = s.admit("bob").ok().unwrap();
        let _b2 = s.admit("bob").ok().unwrap();
        let c1 = s.admit("cy").ok().unwrap();
        // Five in all: the sixth is refused, whoever it is, and isn't counted.
        assert!(matches!(s.admit("cy"), Err(Fail(1040, ..))));
        assert!(matches!(s.admit("dee"), Err(Fail(1040, ..))));
        assert_eq!(s.conns.lock().unwrap().values().sum::<usize>(), 5);
        assert!(!s.conns.lock().unwrap().contains_key("dee"));
        // One ends: its place is free, for its account and in all.
        drop(a1);
        assert!(matches!(s.admit("bob"), Err(Fail(1203, ..))));
        let _a3 = s.admit("ann").ok().unwrap();
        drop(c1);
        let _d = s.admit("dee").ok().unwrap();
        assert!(matches!(s.admit("cy"), Err(Fail(1040, ..))));
    }

    #[test]
    fn a_limits_file_says_one_thing_or_is_refused() {
        use limits::{Limits, Own};
        let l = Limits::parse("myapp mb=1024 connections=75\n\n  shop   connections=3\r\nbig mb=8796093022207").unwrap();
        assert_eq!(l.of("myapp"), Own { bytes: Some(1 << 30), connections: Some(75) });
        assert_eq!(l.of("shop"), Own { bytes: None, connections: Some(3) });
        assert_eq!((l.of("nobody"), l.len()), (Own::default(), 3));
        assert!(Limits::parse("").unwrap().is_empty() && Limits::parse(" \n\n").unwrap().is_empty());
        for bad in [
            "myapp", "mb=5", "a mb", "a mb=", "a mb=0", "a mb=-1", "a mb=+1", "a mb=1.5", "a mb=x", "a mb=1 mb=2", "a connections=0", "a connections=1 connections=1", "a mb=1 ops=25", "a mb=8796093022208", "a mb=99999999999999999999", "a mb=1, connections=2",
            "a mb=1\na mb=2", "a mb = 1", "# note", "a mb=\u{0661}",
        ] {
            assert!(Limits::parse(&format!("ok mb=1\n{bad}")).is_err_and(|e| e.starts_with("line ")), "{bad}");
        }
        assert!(Limits::parse("a mb=1\n\nb nonsense").unwrap_err().starts_with("line 3:"));
    }

    /// Raised and lowered while connected, one account's apart from another's;
    /// a file that can't be read changes nothing; one that is gone gives
    /// everyone the server's limits, not none.
    #[test]
    fn an_account_has_limits_of_its_own_as_the_file_says_now() {
        let dir = std::env::temp_dir().join(format!("beenga-limits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (file, new, users) = (dir.join("limits"), dir.join("limits.new"), dir.join("users"));
        // Whole, by a rename, as the site does it.
        let write = |text: &str| {
            std::fs::write(&new, text).unwrap();
            std::fs::rename(&new, &file).unwrap();
        };
        struct Limited;
        impl Store for Limited {
            fn names(&self) -> Vec<String> {
                vec![]
            }
            fn open(&self, _: &str, create: bool) -> Result<Option<Db>, String> {
                let mut db = Db::in_memory();
                db.set_size_limit(Some(2 << 20));
                Ok(create.then_some(db))
            }
            fn remove(&self, _: &str) -> Result<(), String> {
                Ok(())
            }
        }
        std::fs::write(&users, account("ann", "db=ann") + &account("bob", "db=bobs") + &account("boss", "all")).unwrap();
        let mut s = Server::new(Db::in_memory(), None, Some(Users::load(users.to_str().unwrap()).unwrap()));
        s.store = Some(Box::new(Limited));
        s.max_account_conns = Some(2);
        // There before the database is: it is made with it.
        write("bob mb=3 connections=1");
        s.watch_limits(file.to_str().unwrap()).unwrap();
        let of = |s: &Server, n: &str| s.users.read().unwrap().as_ref().unwrap().rights_of(n).unwrap();
        fn enter<'a>(s: &'a Server, rights: Arc<Rights>, name: &str) -> Session<'a> {
            let base = s.landing(&rights, name, None).ok().unwrap();
            Session { base, rights, user: name.into(), ..session(s) }
        }
        let (mut ann, mut bob) = (enter(&s, of(&s, "ann"), "ann"), enter(&s, of(&s, "bob"), "bob"));
        let limit = |x: &mut Session| one(x, "SHOW USAGE").split('|').nth(2).unwrap().to_string();
        assert_eq!((limit(&mut ann), limit(&mut bob)), ("2.00".into(), "3.00".into()));
        let mb = "INSERT INTO t (body) VALUES (REPEAT('x', 1000000))";
        for x in [&mut ann, &mut bob] {
            assert_eq!(one(x, "CREATE TABLE t (body TEXT)"), "ok");
            assert_eq!([one(x, mb), one(x, mb)], ["ok", "ok"]);
        }
        assert!(one(&mut ann, mb).starts_with("E1114"));
        assert_eq!(one(&mut bob, mb), "ok");
        assert!(one(&mut bob, mb).starts_with("E1114"));
        // Raised while connected and full.
        write("bob mb=3 connections=1\nann mb=4 connections=3");
        s.look_at_limits();
        assert_eq!(one(&mut ann, mb), "ok");
        assert!(one(&mut bob, mb).starts_with("E1114"), "another's limit moved");
        let held: Vec<_> = (0..3).map(|_| s.admit("ann").ok().unwrap()).collect();
        assert!(matches!(s.admit("ann"), Err(Fail(1203, ..))));
        let _b = s.admit("bob").ok().unwrap();
        assert!(matches!(s.admit("bob"), Err(Fail(1203, ..))));
        // A bad line: all as before, and not looked at as if there were none.
        for bad in ["ann mb=1\nbob nonsense", "ann mb=0"] {
            write(bad);
            s.look_at_limits();
            assert_eq!((limit(&mut ann), limit(&mut bob)), ("4.00".into(), "3.00".into()));
            assert!(matches!(s.admit("ann"), Err(Fail(1203, ..))));
        }
        // Lowered below what is stored: only what adds is refused.
        write("ann mb=1 connections=1");
        s.look_at_limits();
        assert_eq!((limit(&mut ann), limit(&mut bob)), ("1.00".into(), "2.00".into()));
        assert!(one(&mut ann, "INSERT INTO t (body) VALUES ('y')").starts_with("E1114"));
        assert_eq!(one(&mut ann, "SELECT COUNT(*) FROM t"), "3");
        assert_eq!([one(&mut ann, "DELETE FROM t WHERE id = 1"), one(&mut ann, "UPDATE t SET body = 'z' WHERE id = 2")], ["ok", "ok"]);
        // Those connected stay, and one more is refused until enough have left.
        assert!(matches!(s.admit("ann"), Err(Fail(1203, ..))));
        drop(held);
        assert!(s.admit("ann").is_ok());
        assert_eq!(one(&mut ann, "DROP TABLE t"), "ok");
        // Gone: the server's own, for everyone.
        std::fs::remove_file(&file).unwrap();
        s.look_at_limits();
        assert_eq!((limit(&mut ann), limit(&mut bob)), ("2.00".into(), "2.00".into()));
        let _two = [s.admit("ann").ok().unwrap(), s.admit("ann").ok().unwrap()];
        assert!(matches!(s.admit("ann"), Err(Fail(1203, ..))));
        // Looking doesn't count as using it: it can be dropped.
        drop(bob);
        assert_eq!(one(&mut session(&s), "DROP DATABASE bobs"), "ok");
        // At the start a bad line is refused.
        write("ann mb=lots");
        assert!(limits::Limits::load(file.to_str().unwrap()).is_err_and(|e| e.contains("line 1")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn databases_are_made_used_and_dropped_each_apart() {
        let s = Server::new(Db::in_memory(), None, None);
        let mut a = session(&s);
        let mut b = session(&s);
        assert_eq!(one(&mut a, "SELECT DATABASE()"), "beenga");
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        assert_eq!(one(&mut a, "CREATE DATABASE shop"), "ok");
        assert!(one(&mut a, "CREATE DATABASE shop").starts_with("E1007"));
        assert_eq!(one(&mut a, "CREATE DATABASE IF NOT EXISTS Shop"), "ok");
        assert_eq!(one(&mut a, "SHOW DATABASES"), "information_schema,beenga,shop");
        // Each database has its own tables, under the same names.
        assert_eq!(one(&mut a, "USE shop"), "ok");
        assert_eq!(one(&mut a, "SELECT DATABASE()"), "shop");
        assert_eq!(one(&mut a, "CREATE TABLE t (n INT)"), "ok");
        assert_eq!(one(&mut a, "INSERT INTO t (n) VALUES (7)"), "ok");
        assert_eq!(one(&mut a, "SELECT DATABASE(), SUM(n) FROM t"), "shop|7");
        assert_eq!(one(&mut b, "SELECT COUNT(*) FROM t"), "0");
        // The database's own name in front of its tables, as ORMs write it.
        assert_eq!(one(&mut a, "SELECT shop.t.n FROM `shop`.`t` WHERE t.n = 7"), "7");
        assert_eq!(one(&mut a, "INSERT INTO shop.t (n) VALUES (8)"), "ok");
        assert_eq!(one(&mut a, "SELECT COUNT(*) FROM t"), "2");
        assert!(one(&mut a, "USE nope").starts_with("E1049"));
        assert!(one(&mut a, "CREATE DATABASE `bad name`").starts_with("E1102"));
        assert!(one(&mut a, "CREATE DATABASE mysql").starts_with("E1007"));
        // A transaction stays in its database.
        assert_eq!(one(&mut a, "BEGIN"), "ok");
        assert!(one(&mut a, "USE beenga").contains("finish the transaction"));
        assert_eq!(one(&mut a, "COMMIT"), "ok");
        // Not dropped while another connection is in it; the main one never.
        assert_eq!(one(&mut b, "USE shop"), "ok");
        assert!(one(&mut a, "DROP DATABASE shop").contains("in use by 1 other"));
        assert_eq!(one(&mut b, "USE beenga"), "ok");
        assert!(one(&mut a, "DROP DATABASE beenga").contains("can't be dropped"));
        assert_eq!(one(&mut a, "DROP DATABASE shop"), "ok");
        assert_eq!(one(&mut a, "SELECT DATABASE()"), "beenga");
        assert!(one(&mut a, "DROP DATABASE shop").starts_with("E1008"));
        assert_eq!(one(&mut a, "DROP DATABASE IF EXISTS shop"), "ok");
        assert_eq!(one(&mut a, "SHOW DATABASES"), "information_schema,beenga");
        // Only an account with every right makes or drops a database.
        let mut limited = session(&s);
        limited.rights = Arc::new(Rights::parse("read=t").unwrap());
        assert!(one(&mut limited, "CREATE DATABASE x").starts_with("E1044"));
    }

    /// Every client gets in with what it has, the hybrid whenever it has
    /// that; and a server told to take one group takes no other.
    #[test]
    fn a_client_gets_the_best_key_exchange_it_has() {
        use rustls::crypto::{aws_lc_rs::{default_provider, kx_group}, SupportedKxGroup};
        use rustls::NamedGroup as N;
        let d = std::env::temp_dir().join(format!("beenga-groups-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (cert, key) = (d.join("cert.pem").display().to_string(), d.join("key.pem").display().to_string());
        let made = std::process::Command::new("openssl")
            .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-subj", "/CN=localhost", "-days", "2", "-addext", "subjectAltName=DNS:localhost", "-addext", "basicConstraints=critical,CA:FALSE", "-keyout", &key, "-out", &cert])
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls::pki_types::pem::PemObject::from_pem_file(&cert).unwrap()).unwrap();
        let agreed = |server: Option<&str>, client: &[&'static dyn SupportedKxGroup]| -> Option<N> {
            let config = Tls::from_files(&cert, &key, server, true).unwrap().config;
            let mut provider = default_provider();
            provider.kx_groups = client.to_vec();
            let c = rustls::ClientConfig::builder_with_provider(Arc::new(provider)).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots.clone()).with_no_client_auth();
            let mut c = rustls::ClientConnection::new(Arc::new(c), "localhost".try_into().unwrap()).unwrap();
            let mut s = rustls::ServerConnection::new(config).unwrap();
            for _ in 0..10 {
                let mut b = Vec::new();
                while c.wants_write() {
                    c.write_tls(&mut b).unwrap();
                }
                let mut at = &b[..];
                while !at.is_empty() {
                    s.read_tls(&mut at).unwrap();
                    s.process_new_packets().ok()?;
                }
                let mut b = Vec::new();
                while s.wants_write() {
                    s.write_tls(&mut b).unwrap();
                }
                let mut at = &b[..];
                while !at.is_empty() {
                    c.read_tls(&mut at).unwrap();
                    c.process_new_packets().unwrap();
                }
            }
            assert!(!c.is_handshaking() && !s.is_handshaking());
            s.negotiated_key_exchange_group().map(|g| g.name())
        };
        let (h, x, p, q) = (kx_group::X25519MLKEM768, kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1);
        for (server, client, want) in [
            (None, &[h][..], Some(N::X25519MLKEM768)),
            (None, &[p, q, x, h], Some(N::X25519MLKEM768)),
            (None, &[x], Some(N::X25519)),
            (None, &[p], Some(N::secp256r1)),
            (None, &[q], Some(N::secp384r1)),
            (Some("hybrid"), &[p, x, h], Some(N::X25519MLKEM768)),
            (Some("hybrid"), &[x, p, q], None),
            (Some("classical"), &[h, x], Some(N::X25519)),
            (Some("classical"), &[p, q], None),
        ] {
            assert_eq!(agreed(server, client), want, "{server:?} {:?}", client.iter().map(|g| g.name()).collect::<Vec<_>>());
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Whoever is sent the changes has every row of every database, and
    /// whoever has a standby take over leaves two servers that take writes.
    #[test]
    fn only_every_right_is_sent_changes_or_has_it_take_over() {
        let mut s = Server::new(Db::in_memory(), None, None);
        let marker = std::env::temp_dir().join(format!("beenga-rights-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        assert!(s.stand_by(standby::Leader { host: "localhost".into(), port: 1, user: String::new(), password: String::new(), tls: None, marker: marker.clone() }));
        for rights in ["read=t", "read=t;write=t", "db=shop"] {
            let mut x = session(&s);
            x.rights = Arc::new(Rights::parse(rights).unwrap());
            for q in ["SEND PLACES WAIT 1", "SEND CHANGES OF beenga AFTER 0 ''", "TAKE OVER"] {
                assert!(one(&mut x, q).starts_with("E1227"), "{rights}: {q}: {}", one(&mut x, q));
            }
            assert!(!one(&mut x, "SHOW STANDBY").contains("follows"), "{rights}");
        }
        assert!(s.is_standby() && !marker.exists());
        assert_eq!(one(&mut session(&s), "TAKE OVER"), "ok");
        assert!(!s.is_standby() && marker.exists());
        std::fs::remove_file(&marker).unwrap();
    }

    #[test]
    fn a_refused_value_has_mysqls_number() {
        let mut db = Db::in_memory();
        db.execute("CREATE TABLE t (a INT NOT NULL, b TINYINT, c VARCHAR(3), d DATE, e ENUM('x', 'y'), f DECIMAL(4, 2), g INT NOT NULL DEFAULT 1)").unwrap();
        db.execute("INSERT INTO t (a) VALUES (1)").unwrap();
        for (sql, code, state) in [
            ("INSERT INTO t (a) VALUES (NULL)", 1048, "23000"),
            ("INSERT INTO t (a, g) VALUES (1, NULL)", 1048, "23000"),
            ("UPDATE t SET a = NULL", 1048, "23000"),
            ("INSERT INTO t (b) VALUES (1)", 1364, "HY000"),
            ("INSERT INTO t (a, b) VALUES (1, 300)", 1264, "22003"),
            ("UPDATE t SET b = -129", 1264, "22003"),
            ("INSERT INTO t (a, f) VALUES (1, 100)", 1264, "22003"),
            ("INSERT INTO t (a, c) VALUES (1, 'four')", 1406, "22001"),
            ("UPDATE t SET c = 'four'", 1406, "22001"),
            ("INSERT INTO t (a, d) VALUES (1, 'soon')", 1292, "22007"),
            ("INSERT INTO t (a, e) VALUES (1, 'z')", 1265, "01000"),
            ("INSERT INTO t (a, nope) VALUES (1, 2)", 1054, "42S22"),
        ] {
            let f = Fail::from(db.execute(sql).map(|_| ()).unwrap_err());
            assert_eq!((f.0, f.1), (code, state), "{sql}: {}", f.2);
        }
        assert!(value_refused("a text that says column x can't be NULL").is_none());
    }

    #[test]
    fn collate_is_left_out_of_what_asks_the_catalogue_and_nowhere_else() {
        let got = info_sql("SELECT IF(extra COLLATE utf8mb3_general_ci = 'a collate b', 1, 0), collation FROM information_schema.columns WHERE table_name COLLATE `x` = 't'").unwrap();
        assert!(!got.contains("COLLATE") && !got.contains("general_ci") && !got.contains("`x`") && got.contains("'a collate b'") && got.contains(", collation FROM"), "{got}");
        assert_eq!(info_sql("SELECT a COLLATE utf8mb4_bin FROM t"), None);
        for c in ["routine_comment", "dtd_identifier"] {
            assert!(info_sql(&format!("SELECT {c} FROM information_schema.routines")).is_some());
        }
    }

    #[test]
    fn too_many_failed_logins_refuse_the_name_and_the_address_for_a_while() {
        let mut s = Server::new(Db::in_memory(), None, None);
        s.login_failures = 3;
        s.login_lock = Duration::from_millis(300);
        let ann = ["name:ann".to_string(), "addr:10.0.0.1".to_string()];
        for _ in 0..2 {
            s.login_result(&ann, false);
            assert_eq!(s.locked_out(&ann), None);
        }
        s.login_result(&ann, false);
        assert!(s.locked_out(&ann).is_some());
        // The name is refused from anywhere; the address, shared by many, not yet.
        assert!(s.locked_out(&["name:ann".into(), "addr:10.0.0.2".into()]).is_some());
        assert_eq!(s.locked_out(&["name:bob".into(), "addr:10.0.0.1".into()]), None);
        // Failures spread over many names from one address lock the address at 4 x 3.
        for i in 0..9 {
            s.login_result(&[format!("name:n{i}"), "addr:10.0.0.1".into()], false);
        }
        assert!(s.locked_out(&["name:bob".into(), "addr:10.0.0.1".into()]).is_some());
        assert_eq!(s.locked_out(&["name:bob".into(), "addr:10.0.0.2".into()]), None);
        // After the lock, one more failure locks again at once.
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(s.locked_out(&ann), None);
        s.login_result(&ann, false);
        assert!(s.locked_out(&ann).is_some());
        // A login that works clears the count.
        std::thread::sleep(Duration::from_millis(350));
        s.login_result(&ann, true);
        s.login_result(&ann, false);
        assert_eq!(s.locked_out(&ann), None);
    }

    #[test]
    fn the_accounts_file_is_read_again_when_it_changes() {
        let dir = std::env::temp_dir().join(format!("beenga-acc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("users");
        let f = file.to_str().unwrap();
        std::fs::write(&file, account("ann", "all") + &account("bob", "read=t")).unwrap();
        let mut s = Server::new(Db::in_memory(), None, Some(Users::load(f).unwrap()));
        s.watch_users(f);
        let rights = |s: &Server, n: &str| s.accounts().unwrap().rights_of(n).map(|r| r.text());
        assert_eq!(rights(&s, "bob").as_deref(), Some("read=t"));
        // Changed: bob may write now, ann is gone.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(&file, account("bob", "read=t;write=t") + &account("cy", "all")).unwrap();
        assert_eq!(rights(&s, "bob").as_deref(), Some("read=t;write=t"));
        assert_eq!(rights(&s, "ann"), None);
        // A file that doesn't read keeps the accounts there were.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(&file, "not an account\n").unwrap();
        assert_eq!(rights(&s, "cy").as_deref(), Some("all"));
        // remove_user takes one account out.
        std::fs::write(&file, account("bob", "all") + &account("cy", "all")).unwrap();
        accounts::remove_user(f, "bob").unwrap();
        assert!(accounts::remove_user(f, "bob").is_err());
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(rights(&s, "bob"), None);
        assert_eq!(rights(&s, "cy").as_deref(), Some("all"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
