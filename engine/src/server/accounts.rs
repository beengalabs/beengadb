//! Accounts, passwords and rights. Tables are made while
//! the server runs, so a right may name a table that doesn't exist yet, and
//! only an account with every right may create or drop tables.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::Arc;

/// What an account may do: the tables it may read and the tables it may
/// write. None means every table, and both None means every right.
///
/// An account with a home is kept to that one database: it logs in there,
/// can't use, see, make or drop another, and its rights are rights there.
#[derive(Debug, Clone, PartialEq)]
pub struct Rights {
    pub read: Option<BTreeSet<String>>,
    pub write: Option<BTreeSet<String>>,
    pub home: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Access {
    Read,
    Write,
}

impl Rights {
    pub fn all() -> Rights {
        Rights { read: None, write: None, home: None }
    }

    /// Every right on the whole server: every table, and every database.
    pub fn is_all(&self) -> bool {
        self.full() && self.home.is_none()
    }

    /// Every right where the account may be: it may make and drop tables there.
    pub fn full(&self) -> bool {
        self.read.is_none() && self.write.is_none()
    }

    /// "all", or "read=<tables>;write=<tables>" with either part left out.
    /// "db=<database>" before them keeps the account to that database;
    /// alone, it gives every right there.
    pub fn parse(text: &str) -> Result<Rights, String> {
        if text == "all" {
            return Ok(Rights::all());
        }
        let (home, text) = match text.strip_prefix("db=") {
            Some(rest) => {
                let (name, rest) = rest.split_once(';').map_or((rest, None), |(n, r)| (n, Some(r)));
                let ok = !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') && !name.starts_with(|c: char| c.is_ascii_digit());
                if !ok || ["information_schema", "performance_schema", "mysql", "sys"].contains(&name) {
                    return Err(format!("{name:?}: a database is 1 to 64 lower-case letters, digits or _, not starting with a digit"));
                }
                match rest {
                    None => return Ok(Rights { read: None, write: None, home: Some(name.to_string()) }),
                    Some(r) => (Some(name.to_string()), r),
                }
            }
            None => (None, text),
        };
        let none = || Some(BTreeSet::new());
        let mut out = Rights { read: none(), write: none(), home };
        let (mut saw_read, mut saw_write) = (false, false);
        for clause in text.split(';') {
            let Some((what, list)) = clause.split_once('=') else { return Err(format!("{clause:?}: expected read=<tables> or write=<tables>")) };
            let seen = match what {
                "read" => &mut saw_read,
                "write" => &mut saw_write,
                "db" => return Err("db=<database> comes first, and once".to_string()),
                _ => return Err(format!("{what:?}: rights are read and write")),
            };
            if std::mem::replace(seen, true) {
                return Err(format!("{what} is given twice"));
            }
            let tables = if list == "*" {
                None
            } else {
                let names: Vec<&str> = list.split(',').collect();
                if names.iter().any(|n| n.is_empty() || n.len() > 64 || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
                    return Err(format!("{list:?}: tables are * or names of letters, digits and _ with commas between"));
                }
                Some(names.into_iter().map(|n| n.to_lowercase()).collect())
            };
            if what == "read" {
                out.read = tables;
            } else {
                out.write = tables;
            }
        }
        Ok(out)
    }

    pub fn may(&self, access: Access, table: &str) -> bool {
        let list = if access == Access::Read { &self.read } else { &self.write };
        list.as_ref().is_none_or(|t| t.contains(table))
    }

    pub fn text(&self) -> String {
        let list = |l: &Option<BTreeSet<String>>| l.as_ref().map_or("*".to_string(), |t| t.iter().cloned().collect::<Vec<_>>().join(","));
        if self.is_all() {
            return "all".to_string();
        }
        let mut parts: Vec<String> = self.home.iter().map(|h| format!("db={h}")).collect();
        if !self.full() {
            // A part with no tables is left out: "read=a" alone means no writes.
            parts.extend([("read", &self.read), ("write", &self.write)].into_iter().filter(|(_, l)| l.as_ref().is_none_or(|t| !t.is_empty())).map(|(what, l)| format!("{what}={}", list(l))));
        }
        parts.join(";")
    }
}

/// Rounds of PBKDF2 for a new password. Each login pays for them once.
pub const ROUNDS: u32 = 600_000;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// The accounts that may log in: for each name, the password stretched with
/// PBKDF2-HMAC-SHA256 under its own random salt. The password itself is
/// never stored.
pub struct Users(BTreeMap<String, (u32, Vec<u8>, Vec<u8>, Arc<Rights>)>);

impl Users {
    /// One account a line: name:pbkdf2-sha256:rounds:salt:hash:rights, salt and hash in hex.
    pub fn load(file: &str) -> Result<Users, String> {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
        let mut out = BTreeMap::new();
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let parts: Vec<&str> = line.trim().split(':').collect();
            let bad = || format!("{file} line {}: expected name:pbkdf2-sha256:rounds:salt:hash:rights", n + 1);
            let [name, "pbkdf2-sha256", rounds, salt, hash, rights] = parts[..] else { return Err(bad()) };
            let rights = Rights::parse(rights).map_err(|e| format!("{file} line {}: {e}", n + 1))?;
            let rounds: u32 = rounds.parse().map_err(|_| bad())?;
            let (Some(salt), Some(hash)) = (unhex(salt), unhex(hash)) else { return Err(bad()) };
            if rounds == 0 || salt.len() < 16 || hash.len() != 32 {
                return Err(bad());
            }
            if out.insert(name.to_string(), (rounds, salt, hash, Arc::new(rights))).is_some() {
                return Err(format!("{file} line {}: {name} is in the file twice", n + 1));
            }
        }
        Ok(Users(out))
    }

    /// How many accounts there are.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The account's rights now, or None if there is no such account.
    pub fn rights_of(&self, name: &str) -> Option<Arc<Rights>> {
        self.0.get(name).map(|e| Arc::clone(&e.3))
    }

    /// The account's rights if this is its password. A name with no account
    /// takes as long to turn down as a wrong password, so the time doesn't
    /// say which names exist.
    pub fn check(&self, name: &str, password: &[u8]) -> Option<Arc<Rights>> {
        use aws_lc_rs::pbkdf2::{verify, PBKDF2_HMAC_SHA256};
        let stand_in = (ROUNDS, vec![0u8; 16], vec![0u8; 32], Arc::new(Rights::all()));
        let (rounds, salt, hash, rights) = self.0.get(name).unwrap_or(&stand_in);
        let rounds = std::num::NonZeroU32::new(*rounds).expect("checked on loading");
        let right = verify(PBKDF2_HMAC_SHA256, rounds, salt, password, hash).is_ok();
        (right && self.0.contains_key(name)).then(|| Arc::clone(rights))
    }
}

/// Take an account out of the file. A server watching the file ends that
/// account's connections at their next statement.
pub fn remove_user(file: &str, name: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let old = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let lines: Vec<&str> = old.lines().filter(|l| !l.trim().is_empty()).collect();
    let kept: Vec<&str> = lines.iter().copied().filter(|l| l.split(':').next() != Some(name)).collect();
    if kept.len() == lines.len() {
        return Err(format!("there's no account {name} in {file}"));
    }
    let fresh = format!("{file}.new");
    let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&fresh).map_err(|e| format!("{fresh}: {e}"))?;
    let text = if kept.is_empty() { String::new() } else { kept.join("\n") + "\n" };
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&fresh, file).map_err(|e| format!("{file}: {e}"))?;
    Ok(())
}

/// Read a password from standard input and put the account in the file, in
/// place of any account of that name.
pub fn add_user(file: &str, name: &str, rights: &str) -> Result<(), String> {
    let rights = Rights::parse(rights)?;
    use aws_lc_rs::pbkdf2::{derive, PBKDF2_HMAC_SHA256};
    use std::os::unix::fs::OpenOptionsExt;
    if name.is_empty() || name.len() > 32 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("a name is 1 to 32 letters, digits or _".to_string());
    }
    let mut password = String::new();
    std::io::stdin().read_line(&mut password).map_err(|e| e.to_string())?;
    let password = password.trim_end_matches(['\n', '\r']);
    if password.chars().count() < 12 {
        return Err("a password has at least 12 characters".to_string());
    }
    let mut salt = [0u8; 16];
    aws_lc_rs::rand::fill(&mut salt).map_err(|_| "no random bytes to be had".to_string())?;
    let mut hash = [0u8; 32];
    derive(PBKDF2_HMAC_SHA256, std::num::NonZeroU32::new(ROUNDS).expect("not zero"), &salt, password.as_bytes(), &mut hash);
    let old = std::fs::read_to_string(file).unwrap_or_default();
    let mut lines: Vec<String> = old.lines().filter(|l| !l.trim().is_empty() && l.split(':').next() != Some(name)).map(str::to_string).collect();
    lines.push(format!("{name}:pbkdf2-sha256:{ROUNDS}:{}:{}:{}", hex(&salt), hex(&hash), rights.text()));
    // Written whole to a new file readable by its owner alone, then put in place.
    let fresh = format!("{file}.new");
    let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&fresh).map_err(|e| format!("{fresh}: {e}"))?;
    f.write_all((lines.join("\n") + "\n").as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&fresh, file).map_err(|e| format!("{file}: {e}"))?;
    Users::load(file).map(|_| ())
}
