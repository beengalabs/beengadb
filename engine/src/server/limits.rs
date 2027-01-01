//! Limits for one account: how large its
//! database may be, and how many connections it may have at once. An account
//! with no line in the file has the server's own limits.

use super::Server;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// What one line gives. None: the server's own limit.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Own {
    pub bytes: Option<u64>,
    pub connections: Option<usize>,
}

/// One account a line: `name mb=1024 connections=75`, either or both.
#[derive(Default, Debug, PartialEq)]
pub struct Limits(BTreeMap<String, Own>);

impl Limits {
    /// Nothing there is no limits of anyone's own, as an empty file is.
    pub fn load(file: &str) -> Result<Limits, String> {
        match std::fs::read_to_string(file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Limits::default()),
            Err(e) => Err(format!("{file}: {e}")),
            Ok(text) => Limits::parse(&text).map_err(|e| format!("{file} {e}")),
        }
    }

    pub fn parse(text: &str) -> Result<Limits, String> {
        let mut out = BTreeMap::new();
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let bad = |why: &str| format!("line {}: {why}: expected <account> mb=<n> connections=<n>", n + 1);
            let mut words = line.split_ascii_whitespace();
            let name = words.next().filter(|w| !w.contains('=')).ok_or_else(|| bad("no account"))?;
            let mut own = Own::default();
            for w in words {
                let (what, n) = w.split_once('=').ok_or_else(|| bad(w))?;
                // Digits alone: parse takes a sign too.
                let n: u64 = Some(n).filter(|n| n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()).filter(|n| *n > 0).ok_or_else(|| bad(w))?;
                match what {
                    "mb" if own.bytes.is_none() => own.bytes = Some(n.checked_mul(1 << 20).filter(|b| *b <= i64::MAX as u64).ok_or_else(|| bad(w))?),
                    "connections" if own.connections.is_none() => own.connections = Some(usize::try_from(n).map_err(|_| bad(w))?),
                    _ => return Err(bad(w)),
                }
            }
            if own == Own::default() {
                return Err(bad("no limit"));
            }
            if out.insert(name.to_string(), own).is_some() {
                return Err(bad("this account is in the file twice"));
            }
        }
        Ok(Limits(out))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn of(&self, account: &str) -> Own {
        self.0.get(account).copied().unwrap_or_default()
    }
}

/// A file as it was when it was last read, to see that it changed.
pub(super) type Stamp = Option<(std::time::SystemTime, u64, u64)>;

fn stamp(file: &str) -> Stamp {
    let m = std::fs::metadata(file).ok()?;
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let number = 0;
    Some((m.modified().ok()?, m.len(), number))
}

/// The size limit a database has: the server's as it was opened, and the one
/// it is held to now. 0 is none.
#[derive(Default)]
pub(super) struct Held {
    server: u64,
    now: AtomicU64,
}

impl Held {
    pub fn new(server: Option<u64>) -> Held {
        Held { server: server.unwrap_or(0), now: AtomicU64::new(server.unwrap_or(0)) }
    }
}

impl Server {
    /// Hold accounts to the limits in this file, from now on and as it changes.
    pub fn watch_limits(&mut self, file: &str) -> Result<(), String> {
        let seen = stamp(file);
        *self.limits.write().unwrap() = Arc::new(Limits::load(file)?);
        self.limits_file = Some(file.to_string());
        *self.limits_seen.lock().unwrap() = seen;
        self.hold_all();
        Ok(())
    }

    /// Look again, for as long as the server runs, on a thread of its own.
    pub fn keep_limits(&self) {
        while self.limits_file.is_some() {
            std::thread::sleep(Duration::from_millis(500));
            self.look_at_limits();
        }
    }

    pub(super) fn look_at_limits(&self) {
        let Some(file) = &self.limits_file else { return };
        let mut seen = self.limits_seen.lock().unwrap();
        let now = stamp(file);
        if now != *seen {
            *seen = now;
            match Limits::load(file) {
                Ok(l) => {
                    self.note("LIMITS", &format!("reloaded {file}: {} accounts with limits of their own", l.len()));
                    *self.limits.write().unwrap() = Arc::new(l);
                }
                Err(e) => {
                    eprintln!("beengad: the limits before stay: {e}");
                    self.note("LIMITS", &format!("NOT reloaded, the limits before stay: {e}"));
                }
            }
        }
        // Each time: an account may have been made, or its database opened, since.
        self.hold_all();
    }

    /// The size a database is held to: its account's own, or the server's.
    /// It is the account's that is kept to that database, whatever its name.
    fn size_for(&self, limits: &Limits, base: &str, server: u64) -> u64 {
        if limits.is_empty() {
            return server;
        }
        let users = self.users.read().unwrap().clone();
        let home = |account: &str| users.as_ref().and_then(|u| u.rights_of(account)).and_then(|r| r.home.clone());
        // Two accounts kept to one database: the larger.
        limits.0.iter().filter(|(a, _)| home(a).as_deref() == Some(base)).filter_map(|(_, o)| o.bytes).max().unwrap_or(server)
    }

    /// The limit a database is opened with. With the list of databases held.
    pub(super) fn hold_new(&self, name: &str, db: &mut crate::Db) -> Held {
        let held = Held::new(db.usage().1);
        let limits = self.limits.read().unwrap().clone();
        let want = self.size_for(&limits, name, held.server);
        if want != held.server {
            db.set_size_limit(Some(want));
            held.now.store(want, Ordering::SeqCst);
        }
        held
    }

    fn hold_all(&self) {
        let limits = self.limits.read().unwrap().clone();
        // The database alone is taken along, not its place in the list: that
        // would look like a connection using it, and it couldn't be dropped.
        let change: Vec<_> = {
            let bases = self.bases.read().unwrap();
            let of = |(name, b): (&String, &Arc<super::Base>)| {
                let want = self.size_for(&limits, name, b.held.server);
                (b.held.now.swap(want, Ordering::SeqCst) != want).then(|| (Arc::clone(&b.db), want))
            };
            bases.iter().filter_map(of).collect()
        };
        for (db, want) in change {
            if let Ok(mut db) = db.alone() {
                db.set_size_limit((want > 0).then_some(want));
            }
        }
    }
}
