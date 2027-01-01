//! One database put back from a backup while the server runs:
//!
//!   RESTORE DATABASE shop FROM '20261229T012201Z'            in its place
//!   RESTORE DATABASE shop FROM '20261229T012201Z' AS before  beside it
//!
//! It is brought out and checked by another process, beside the others, while
//! all go on. Only then is the one there now closed, put aside and replaced.

use super::{base_name, blocking, standby, Answer, Db, Fail, Server, Session, SYSTEM_BASES};
use crate::backup;
use crate::sql::Tok;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

fn no(m: impl Into<String>) -> Fail {
    Fail(1105, "HY000", m.into())
}

impl Session<'_> {
    pub(super) fn put_back(&mut self, toks: &[Tok]) -> Result<Answer, Fail> {
        if !self.rights.is_all() {
            return Err(Fail(1044, "42000", "putting a database back needs every right".into()));
        }
        let name = |i: usize| match toks.get(i) {
            Some(Tok::Word(w) | Tok::Quoted(w)) => Some(w.as_str()),
            _ => None,
        };
        let is = |i: usize, w: &str| matches!(toks.get(i), Some(Tok::Word(x)) if x == w);
        let end = |i: usize| toks.get(i).is_none_or(|t| *t == Tok::Sym(";"));
        let (what, to) = match (name(2), is(3, "from"), toks.get(4)) {
            (Some(n), true, Some(Tok::Str(from))) if end(5) => ((n, from), None),
            (Some(n), true, Some(Tok::Str(from))) if is(5, "as") && name(6).is_some() && end(7) => ((n, from), name(6)),
            _ => return Err(Fail(1064, "42000", "RESTORE DATABASE <name> FROM '<backup>' [AS <new name>]: SHOW BACKUPS lists them".into())),
        };
        // It takes as long as the database is large.
        blocking();
        let into = self.server.put_back(what.0, what.1, to)?;
        if into == self.base.name {
            self.base = self.server.base(&into)?;
        }
        Ok(Answer::Done { affected: 1, last_id: None, matched: 0 })
    }
}

impl Server {
    /// Gives the name it has now.
    fn put_back(&self, name: &str, from: &str, to: Option<&str>) -> Result<String, Fail> {
        if self.is_standby() {
            return Err(standby::read_only());
        }
        let known = |n: &str| base_name(n).map_err(|m| Fail(1102, "42000", m));
        let (name, into) = (known(name)?, known(to.unwrap_or(name))?);
        if into == self.main || SYSTEM_BASES.contains(&into.as_str()) {
            return Err(no(format!("{into} is the server's main database, kept in its data file: put it back AS another name, or all of them with --restore")));
        }
        let (Some(b), Some(store)) = (&self.backups, &self.store) else { return Err(no("this server takes no backups: SERVER_BACKUPS")) };
        // A name that says a moment, so never a path to somewhere else.
        let backup = b.folder.join(from);
        if backup::stamped(from).is_none() || backup::says(&backup).is_err() {
            return Err(no(format!("there is no backup '{from}': SHOW BACKUPS lists them")));
        }
        let taken = || Fail(1007, "HY000", format!("Can't put back as '{into}'; database exists"));
        if to.is_some() && self.is_there(&self.bases.read().unwrap(), &into) {
            return Err(taken());
        }
        let Ok(_one) = self.putting.try_lock() else { return Err(no("another database is being put back: try again when it is done")) };
        let place = store.bring(&backup, (name != self.main).then_some(&name)).map_err(no)?;
        loop {
            let there = self.bases.read().unwrap().get(&into).cloned();
            if let (Some(b), None) = (there, to) {
                // Who is in it is sent away, and what runs now ends first.
                // Nobody else waits for that: the list isn't held.
                b.gone.store(true, Ordering::SeqCst);
                while let Ok(db) = b.db.alone() {
                    // A checkpoint being written would leave its file behind.
                    if db.checkpoint_running() {
                        drop(db);
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    // Its files are let go of, whoever still holds the base.
                    drop(db.close(Db::in_memory()));
                }
                b.woke();
            }
            let mut bases = self.bases.write().unwrap();
            if to.is_some() && self.is_there(&bases, &into) {
                drop(bases);
                let _ = std::fs::remove_dir_all(&place);
                return Err(taken());
            }
            // Opened, or dropped and made again, since.
            if bases.get(&into).is_some_and(|b: &Arc<_>| !b.gone.load(Ordering::SeqCst)) {
                continue;
            }
            // Whatever comes of the next line, it is opened from what is there.
            bases.remove(&into);
            store.settle(&place, &into).map_err(|e| no(format!("database {into}: {e}")))?;
            break;
        }
        self.note("DATABASE", &format!("PUT BACK {into} from {name} in {from}"));
        self.base(&into)?;
        Ok(into)
    }
}
