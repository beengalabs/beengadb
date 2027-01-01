//! Old history deleted by the server itself: `SERVER_HISTORY_MB`.
//!
//! What stands for it is made and checked by another process, `beengad
//! --make-base`, while all go on. This one then gives it its name and deletes
//! the parts of the log before it, which is quick, with the list of databases
//! held: none is dropped or replaced by another meanwhile.

use super::{backups, Server};
use crate::base::{self, Due, Look};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub struct History {
    /// The main database's data file and page file. The others are beside it.
    pub data: PathBuf,
    pub pages: PathBuf,
    /// Kept in any case, in bytes.
    pub most: u64,
    /// How often to look.
    pub every: Duration,
    /// How long after one that failed that database is tried again.
    pub again: Duration,
    pub look: Look,
    /// This program.
    pub program: PathBuf,
}

/// A standby this many bytes behind would need all rows sent again.
pub(super) const NEAR: u64 = 1 << 20;
/// It is waited for this long, if it is connected.
const PATIENCE: Duration = Duration::from_secs(3600);

impl Server {
    /// For as long as the server runs, on a thread of its own.
    pub fn keep_history(&self) {
        let Some(h) = &self.history else { return };
        let mut not_before: HashMap<String, Instant> = HashMap::new();
        let mut waits: HashMap<String, Instant> = HashMap::new();
        loop {
            std::thread::sleep(h.every);
            for name in self.base_names() {
                if not_before.get(&name).is_some_and(|t| Instant::now() < *t) {
                    continue;
                }
                match self.forget_history(h, &name, &mut waits) {
                    Ok(None) => {}
                    Ok(Some(f)) => {
                        let said = format!("{name}: {} MB of history before transaction {} deleted", f.bytes >> 20, f.transactions);
                        eprintln!("beengad: {said}");
                        self.note("HISTORY", &said);
                    }
                    Err(e) => {
                        eprintln!("beengad: history: {name}: {e}");
                        self.note("HISTORY", &format!("{name}: FAILED {e}"));
                        not_before.insert(name, Instant::now() + h.again);
                    }
                }
            }
        }
    }

    fn forget_history(&self, h: &History, name: &str, waits: &mut HashMap<String, Instant>) -> Result<Option<base::Folded>, String> {
        let (data, pages) = if name == self.main {
            (h.data.clone(), h.pages.clone())
        } else {
            let d = crate::parts::beside(&h.data, ".databases").join(name).join("data");
            (d.clone(), crate::parts::beside(&d, ".pages"))
        };
        match base::due(&data, &pages, h.most, &h.look) {
            Ok(Due::Base) => {}
            Ok(Due::Nothing) => return Ok(None),
            Ok(Due::Checkpoint) => {
                // They go by how many rows changed. The same few, changed all
                // the time, make a long log and no checkpoint.
                if let Ok(b) = self.base(name) {
                    if let Ok(mut db) = b.lock() {
                        db.ask_checkpoint();
                    }
                }
                return Ok(None);
            }
            // Dropped just now, or a page file being written: the next time.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        }
        if self.a_standby_is_behind(name) && waits.entry(name.to_string()).or_insert_with(Instant::now).elapsed() < PATIENCE {
            return Ok(None);
        }
        waits.remove(name);
        let Ok(was) = self.base(name) else { return Ok(None) };
        let made = backups::run(Command::new(&h.program).arg("--make-base").arg(&data).arg(&pages));
        let bases = self.bases.read().unwrap();
        // Dropped, or another in its place, since: what was made is of neither.
        if !bases.get(name).is_some_and(|b| Arc::ptr_eq(b, &was) && !b.gone.load(Ordering::SeqCst)) {
            return Ok(None);
        }
        made?;
        if !base::is_made(&data) {
            return Ok(None);
        }
        base::settle(&data, &pages, &h.look).map(Some).map_err(|e| e.to_string())
    }
}
