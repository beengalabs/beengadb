//! Backups the server takes by itself.
//!
//! Each is taken by another process, `beengad --backup-dated`: it opens every
//! database again to see that the copy is whole, and that memory shouldn't be
//! this server's, nor a fault there end it.

use super::Server;
use crate::backup;
use crate::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub struct Backups {
    pub data: PathBuf,
    /// A folder of dated backups.
    pub folder: PathBuf,
    pub every: Duration,
    /// How long each is kept.
    pub days: u64,
    /// Run after each good one, with its folder: to copy it somewhere else.
    pub then: Option<PathBuf>,
    /// The program that takes them: this one.
    pub program: PathBuf,
    /// How long after one that failed the next is tried.
    pub again: Duration,
    pub now: Mutex<Now>,
}

#[derive(Default)]
pub struct Now {
    /// Since when one is being taken, or copied on.
    busy: Option<(&'static str, Instant)>,
    /// What went wrong the last time, until one goes well.
    trouble: Option<String>,
}

/// What a program that failed says of why.
pub fn run(c: &mut Command) -> Result<(), String> {
    let out = c.output().map_err(|e| format!("{}: {e}", c.get_program().to_string_lossy()))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it said nothing");
    Err(format!("{} ({})", said.trim_start_matches("beengad: "), out.status))
}

impl Backups {
    /// How long until the next is due, going by the last one there.
    fn due_in(&self, now: SystemTime) -> Duration {
        let last = backup::dated_there(&self.folder).ok().and_then(|l| l.last().map(|l| l.0));
        // One from the future, after the clock was put right, says nothing.
        last.and_then(|t| now.duration_since(t).ok()).map_or(Duration::ZERO, |ago| self.every.saturating_sub(ago))
    }

    fn step<T>(&self, what: &'static str, f: impl FnOnce() -> T) -> T {
        self.now.lock().unwrap().busy = Some((what, Instant::now()));
        let r = f();
        self.now.lock().unwrap().busy = None;
        r
    }

    fn take(&self) -> Result<PathBuf, String> {
        self.step("being taken", || run(Command::new(&self.program).arg("--backup-dated").arg(&self.data).arg(&self.folder).arg(self.days.to_string())))?;
        backup::dated_there(&self.folder).map_err(|e| e.to_string())?.pop().map(|l| l.1).ok_or_else(|| "it said it was done, and there is no backup".into())
    }

    fn copy_on(&self, place: &Path) -> Result<(), String> {
        let Some(then) = &self.then else { return Ok(()) };
        self.step("being copied", || run(Command::new(then).arg(place))).map_err(|e| format!("the backup is whole here, and {} failed: {e}", then.display()))
    }
}

impl Server {
    /// Take backups for as long as the server runs, on a thread of its own.
    pub fn keep_backups(&self) {
        let Some(b) = &self.backups else { return };
        // Taken and not yet copied on.
        let mut left: Option<PathBuf> = None;
        loop {
            let due = b.due_in(SystemTime::now());
            if left.is_none() && !due.is_zero() {
                // Looked at again now and then: the clock may be put right meanwhile.
                std::thread::sleep(due.min(Duration::from_secs(60)));
                continue;
            }
            let r = match left.take() {
                Some(p) if p.exists() && !due.is_zero() => Ok(p),
                _ => b.take(),
            };
            let r = r.and_then(|p| {
                b.copy_on(&p).inspect_err(|_| left = Some(p.clone()))?;
                Ok(p)
            });
            match r {
                Ok(p) => {
                    b.now.lock().unwrap().trouble = None;
                    self.note("BACKUP", &format!("DONE {}", p.display()));
                }
                Err(e) => {
                    eprintln!("beengad: backup: {e}");
                    self.note("BACKUP", &format!("FAILED {e}"));
                    b.now.lock().unwrap().trouble = Some(e);
                    std::thread::sleep(b.again);
                }
            }
        }
    }

    /// SHOW BACKUPS: those there are, one being taken, and what went wrong last.
    pub(super) fn show_backups(&self) -> Vec<Vec<Value>> {
        let Some(b) = &self.backups else { return Vec::new() };
        let text = |s: &str| Value::Text(s.to_string());
        let line = |state: &str, taken: Value, n: [Value; 3], why: &str| {
            let [d, t, r] = n;
            vec![text(state), taken, d, t, r, text(why)]
        };
        let none = || [Value::Null, Value::Null, Value::Null];
        let mut out = Vec::new();
        match backup::dated_there(&b.folder) {
            Err(e) => out.push(line("failed", Value::Null, none(), &e.to_string())),
            Ok(l) => {
                for (_, p) in l {
                    let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                    out.push(match backup::says(&p) {
                        Ok(k) => line("kept", text(&name), [Value::Int(k.len() as i64), Value::Int(k.iter().map(|k| k.transactions).sum::<u64>() as i64), Value::Int(k.iter().map(|k| k.rows).sum::<u64>() as i64)], ""),
                        Err(e) => line("failed", text(&name), none(), &e.to_string()),
                    });
                }
            }
        }
        let now = b.now.lock().unwrap();
        if let Some((what, since)) = now.busy {
            out.push(line(what, Value::Null, none(), &format!("for {} s", since.elapsed().as_secs())));
        }
        if let Some(why) = &now.trouble {
            out.push(line("failed", Value::Null, none(), why));
        }
        out
    }
}
