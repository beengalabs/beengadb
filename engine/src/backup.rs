//! Backups: a copy of a database's log
//! while the server runs, opened again to see that it is one, and put back.
//!
//! The log alone gives the database. It only grows, so what is in its file up
//! to some byte is the database as it was at one moment. Its older parts never
//! change, so they are copied once. Where old history was deleted, the base
//! that stands for it is copied first, and the log from there on.

use crate::base::{self, Look};
use crate::log::LogError;
use crate::parts::{self, Start};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One database in a backup, as it was when it was opened again to check it.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    /// None for the main database, `beenga`.
    pub name: Option<String>,
    pub transactions: u64,
    /// The hash of the last: it stands for all before it.
    pub head: [u8; 32],
    pub tables: u64,
    pub rows: u64,
    /// Bytes copied for it, and bytes of its log in all.
    pub copied: u64,
    pub bytes: u64,
}

const LIST: &str = "backup.txt";
const FIRST_LINE: &str = "BeengaDB backup 1";
/// One with a base in it, which an engine from before 29 December 2026 can't read.
const WITH_BASE: &str = "BeengaDB backup 2";

fn bad(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.into())
}
fn at(p: &Path, e: impl std::fmt::Display) -> io::Error {
    bad(format!("{}: {e}", p.display()))
}

fn folder(p: &Path) -> io::Result<()> {
    if p.is_dir() {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(p).map_err(|e| at(p, e))
}

/// Make the names in a folder safe.
pub fn sync_folder(p: &Path) -> io::Result<()> {
    if cfg!(unix) { File::open(p)?.sync_all() } else { Ok(()) }
}

/// A new file only its owner can read, in the place of whatever was there.
fn make(p: &Path) -> io::Result<File> {
    let _ = std::fs::remove_file(p);
    let mut o = OpenOptions::new();
    o.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(p).map_err(|e| at(p, e))
}

/// Copy a file, and make it safe.
fn copy(from: &mut File, to: &Path) -> io::Result<u64> {
    let mut f = make(to)?;
    let n = io::copy(from, &mut f).map_err(|e| at(to, e))?;
    f.sync_all().map_err(|e| at(to, e))?;
    Ok(n)
}

/// Whether the log in `from` has all that is in the newest part of the one in `had`.
fn goes_on(from: &Path, had: &Path) -> io::Result<bool> {
    let mut h = File::open(had)?;
    let s = Start::read(&mut h)?;
    h.seek(SeekFrom::Start(s.base - s.shift))?;
    let mut old = Vec::new();
    h.read_to_end(&mut old)?;
    old.truncate(old.iter().rposition(|x| *x != 0).map_or(0, |i| i + 1));
    let mut disk = parts::Reader::open(from)?;
    Ok(disk.first(s.first.len())? == s.first && disk.read(s.base, old.len() as u64)? == old)
}

/// A database at one moment: the file of its newest part, where that starts,
/// and what the log gives. Read before anything is written, so that a log that
/// can't be opened never takes the place of a good backup.
fn read(name: &Option<String>, data: &Path, look: &Look) -> io::Result<(Vec<u8>, u64, Kept)> {
    let (db, past, newest) = base::now(data, look).map_err(|e| at(data, e))?;
    Ok((newest.part, newest.start, kept(name.clone(), data, &db, past.bytes.len())?))
}

/// Whether both files are the same base: its first page says which it is.
fn same_base(a: &Path, b: &Path) -> bool {
    let first = |p: &Path| -> io::Result<(u64, Vec<u8>)> {
        let f = File::open(p)?;
        let n = f.metadata()?.len();
        let mut b = Vec::new();
        f.take(1 << 14).read_to_end(&mut b)?;
        Ok((n, b))
    };
    matches!((first(a), first(b)), (Ok(a), Ok(b)) if a == b)
}

/// Write one database to `to`, on top of an earlier copy if there is one: its
/// base if it has one, the log's newest part as it was read, and the older
/// parts from there on that aren't there yet. A base or an older part that
/// `like` has, of the same log in an earlier backup, is linked and takes no
/// more space. An earlier copy keeps the base it has, or none. Gives the bytes written.
fn put(data: &Path, part: &[u8], start: u64, to: &Path, like: Option<&Path>, look: &Look) -> io::Result<u64> {
    folder(to)?;
    let (there, new) = (to.join("data"), to.join("data.new"));
    let mut copied = part.len() as u64;
    let goal = base::path_of(&there);
    if !there.exists() {
        let _ = std::fs::remove_file(&goal);
        let from = base::path_of(data);
        let had = like.map(base::path_of).filter(|h| same_base(h, &from));
        if !had.is_some_and(|h| std::fs::hard_link(h, &goal).is_ok()) {
            match File::open(&from) {
                Ok(mut f) => copied += copy(&mut f, &goal)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(at(&from, e)),
            }
        }
    }
    let from = if goal.exists() { base::needs(&base::mark_of(&goal, look, false)?) } else { 0 };
    let mut f = make(&new)?;
    f.write_all(part).and_then(|()| f.sync_all()).map_err(|e| at(&new, e))?;
    // Under other names until all are there.
    let older = parts::beside(&there, ".parts");
    let mut made = Vec::new();
    let all: Vec<_> = parts::listed(data)?.into_iter().filter(|(b, _)| *b < start).collect();
    for (i, (base, p)) in all.iter().enumerate() {
        let goal = parts::name(&there, *base);
        // The base stands for all of it, or it is there.
        if all.get(i + 1).map_or(start, |n| n.0) <= from || goal.exists() {
            continue;
        }
        folder(&older)?;
        let tmp = parts::beside(&goal, ".new");
        let had = like.map(|l| parts::name(l, *base)).filter(|h| h.metadata().is_ok_and(|h| p.metadata().is_ok_and(|p| p.len() == h.len())));
        let _ = std::fs::remove_file(&tmp);
        if had.is_some_and(|h| std::fs::hard_link(h, &tmp).is_ok()) {
            made.push((tmp, goal));
            continue;
        }
        copied += copy(&mut File::open(p).map_err(|e| at(p, e))?, &tmp)?;
        made.push((tmp, goal));
    }
    if !made.is_empty() {
        sync_folder(&older)?;
        sync_folder(to)?;
    }
    for (tmp, goal) in made {
        std::fs::rename(&tmp, &goal)?;
    }
    if older.is_dir() {
        sync_folder(&older)?;
    }
    std::fs::rename(&new, &there)?;
    sync_folder(to)?;
    Ok(copied)
}

/// Open the copy at `to` from its base, if it has one, and its log, all of it
/// read and its rows counted. Nothing is written.
fn check(name: Option<String>, to: &Path, look: &Look) -> Result<Kept, LogError> {
    let goal = base::path_of(to);
    let mark = if goal.exists() { Some(base::mark_of(&goal, look, true)?) } else { None };
    let (past, _) = base::past(to, mark.as_ref().map_or(0, base::needs))?;
    let n = past.bytes.len();
    let db = base::open(mark.is_some().then_some(goal.as_path()), past, look)?;
    Ok(kept(name, to, &db, n)?)
}

fn kept(name: Option<String>, of: &Path, db: &crate::Db, bytes: usize) -> io::Result<Kept> {
    let (transactions, head) = db.head().ok_or_else(|| at(of, "it has no log"))?;
    let (tables, rows) = db.count_all();
    Ok(Kept { name, transactions, head, tables, rows, copied: 0, bytes: bytes as u64 })
}

/// Every database there is beside a data file: its name and its data file.
fn others(data: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    named(&parts::beside(data, ".databases"))
}
fn named(dir: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r?,
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e?;
        let data = e.path().join("data");
        if let (Some(n), true) = (e.file_name().to_str(), data.is_file()) {
            out.push((n.to_string(), data));
        }
    }
    out.sort();
    Ok(out)
}

/// Back up every database of a data file to a folder, new or with an earlier
/// backup of the same databases. The server may run. Each copy is opened
/// again; the list is written last, once all are whole.
pub fn backup(data: &Path, to: &Path, look: &Look) -> io::Result<Vec<Kept>> {
    backup_like(data, to, look, None)
}

fn backup_like(data: &Path, to: &Path, look: &Look, like: Option<&Path>) -> io::Result<Vec<Kept>> {
    let mut all = vec![(None, data.to_path_buf(), to.to_path_buf())];
    for (n, d) in others(data)? {
        let place = to.join("databases").join(&n);
        all.push((Some(n), d, place));
    }
    folder(to)?;
    if !to.join(LIST).exists() && std::fs::read_dir(to)?.flatten().any(|e| !["data", "data.new", "data.base", "data.parts", "databases"].iter().any(|n| e.file_name() == *n)) {
        return Err(at(to, "this folder has other things in it: give a new one, or one with an earlier backup"));
    }
    let mut done = Vec::new();
    for (name, data, place) in all {
        // History may be deleted while it is copied: a new base is there then, and it is read again.
        let mut tries = 0;
        let (copied, kept) = loop {
            tries += 1;
            let was = base_id(&data);
            let (part, start, kept) = read(&name, &data, look)?;
            parts::step(21)?;
            let had_one = place.join("data").exists();
            let goes = !had_one || match goes_on(&data, &place.join("data")) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(at(&place, "the history since the backup there was deleted, so it can't go on from it. It is left as it is: give a new folder")),
                r => r?,
            };
            if !goes {
                let Some(n) = &name else {
                    return Err(at(to, "the backup there is of another database, or of a later state of this one. It is left as it is"));
                };
                // Dropped, and another made under its name: the first one's copy stays.
                let aside = (1..).map(|i| to.join("databases-before").join(format!("{n}.{i}"))).find(|p| !p.exists()).expect("one is free");
                folder(aside.parent().expect("a folder"))?;
                std::fs::rename(&place, &aside)?;
            }
            let had = like.map(|l| name.as_ref().map_or(l.to_path_buf(), |n| l.join("databases").join(n)).join("data"));
            let had = had.filter(|h| goes_on(&data, h).unwrap_or(false) || same_base(&base::path_of(h), &base::path_of(&data)));
            let copied = put(&data, &part, start, &place, had.as_deref(), look);
            let got = copied.and_then(|c| check(name.clone(), &place.join("data"), look).map(|k| (c, k)).map_err(|e| at(&place, e)));
            let why = match got {
                Ok((c, k)) if (k.transactions, k.head, k.tables, k.rows) == (kept.transactions, kept.head, kept.tables, kept.rows) => break (c, Kept { bytes: k.bytes, ..kept }),
                Ok(_) => at(&place, "what was written isn't what was read: the disk may be failing"),
                Err(e) => e,
            };
            if tries == 5 || base_id(&data) == was && base_id(&place.join("data")) == was || had_one && goes {
                return Err(why);
            }
            // What was begun here has the base from before: begun again.
            erase(&place)?;
            folder(&place)?;
        };
        done.push(Kept { copied, ..kept });
    }
    let list = to.join(LIST);
    let mut f = make(&parts::beside(&list, ".new"))?;
    let based = done.iter().any(|k| base::path_of(&within(to, &k.name).join("data")).exists());
    f.write_all(written(&done, based).as_bytes())?;
    f.sync_all()?;
    std::fs::rename(parts::beside(&list, ".new"), &list)?;
    sync_folder(to)?;
    Ok(done)
}

/// Which base a database has: its first page. Empty for none.
fn base_id(data: &Path) -> Vec<u8> {
    let mut b = Vec::new();
    let _ = File::open(base::path_of(data)).and_then(|f| f.take(1 << 14).read_to_end(&mut b));
    b
}

fn written(all: &[Kept], based: bool) -> String {
    let mut s = format!("{}\n", if based { WITH_BASE } else { FIRST_LINE });
    for k in all {
        let hash: String = k.head.iter().map(|b| format!("{b:02x}")).collect();
        s += &format!("{}\t{}\t{hash}\t{}\t{}\n", k.name.as_deref().unwrap_or("-"), k.transactions, k.tables, k.rows);
    }
    s + "end\n"
}

/// What the list in a backup says: name, transactions, hash, tables, rows.
fn list(from: &Path) -> io::Result<Vec<Kept>> {
    let p = from.join(LIST);
    let text = std::fs::read_to_string(&p).map_err(|e| at(&p, format!("{e}. A backup that didn't finish has none")))?;
    let mut lines = text.lines();
    if !matches!(lines.next(), Some(FIRST_LINE | WITH_BASE)) || !text.ends_with("\nend\n") {
        return Err(at(&p, "this isn't a whole list of a backup"));
    }
    let one = |l: &str| -> Option<Kept> {
        let f: Vec<&str> = l.split('\t').collect();
        let [name, n, hash, tables, rows] = f[..] else { return None };
        let bytes: Vec<u8> = (0..hash.len() / 2).map(|i| u8::from_str_radix(hash.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Option<_>>()?;
        Some(Kept { name: (name != "-").then(|| name.to_string()), transactions: n.parse().ok()?, head: bytes.try_into().ok()?, tables: tables.parse().ok()?, rows: rows.parse().ok()?, copied: 0, bytes: 0 })
    };
    lines.filter(|l| *l != "end").map(|l| one(l).ok_or_else(|| at(&p, format!("this line can't be read: {l}")))).collect()
}

/// One database of a backup, opened: it must be what the list says.
fn one_of(from: &Path, want: &Kept, look: &Look) -> io::Result<Kept> {
    let place = within(from, &want.name);
    let got = check(want.name.clone(), &place.join("data"), look).map_err(|e| at(&place, e))?;
    // A later backup may have copied more and not finished: what the list
    // says must be there, and is what counts.
    if (got.transactions, got.head) != (want.transactions, want.head) && !passes(&place.join("data"), want, look)? {
        return Err(at(&place, format!("this isn't what was backed up: {} transactions, and the list says {}", got.transactions, want.transactions)));
    }
    Ok(got)
}

fn within(backup: &Path, name: &Option<String>) -> PathBuf {
    name.as_ref().map_or(backup.to_path_buf(), |n| backup.join("databases").join(n))
}

/// Open every database in a backup and see that it is what the list says.
pub fn check_backup(from: &Path, look: &Look) -> io::Result<Vec<Kept>> {
    list(from)?.iter().map(|want| one_of(from, want, look)).collect()
}

/// Whether the log's history passes through what the list says.
fn passes(data: &Path, want: &Kept, look: &Look) -> io::Result<bool> {
    let story = base::story(data, look).map_err(|e| at(data, e))?;
    Ok(want.transactions > 0 && story.head_at(want.transactions) == Some(want.head))
}

// ---- One a day -----------------------------------------------------

/// A moment as a folder's name: 20261228T221757Z.
pub fn stamp(t: SystemTime) -> String {
    let s = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = crate::types::civil_from_days((s / 86400) as i64);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", s / 3600 % 24, s / 60 % 60, s % 60)
}

/// The moment a name says, if it is exactly one.
pub fn stamped(name: &str) -> Option<SystemTime> {
    let n = |i: usize, j: usize| name.get(i..j).filter(|x| x.bytes().all(|b| b.is_ascii_digit()))?.parse::<u32>().ok();
    let days = crate::types::days_from_civil(n(0, 4)?.into(), n(4, 6)?, n(6, 8)?);
    let t = UNIX_EPOCH + Duration::from_secs(u64::try_from(days).ok()? * 86400 + u64::from(n(9, 11)? * 3600 + n(11, 13)? * 60 + n(13, 15)?));
    (stamp(t) == name).then_some(t)
}

/// The finished backups in a folder of dated ones, the oldest first.
pub fn dated_there(folder: &Path) -> io::Result<Vec<(SystemTime, PathBuf)>> {
    let entries = match std::fs::read_dir(folder) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r.map_err(|e| at(folder, e))?,
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e?;
        if let Some(t) = e.file_name().to_str().and_then(stamped).filter(|_| e.path().join(LIST).is_file()) {
            out.push((t, e.path()));
        }
    }
    out.sort();
    Ok(out)
}

/// What the list of a backup says it holds.
pub fn says(backup: &Path) -> io::Result<Vec<Kept>> {
    list(backup)
}

/// Its list goes first: what is left of it is no backup, and the next run takes it away.
fn erase(p: &Path) -> io::Result<()> {
    if !p.exists() {
        return Ok(());
    }
    match std::fs::remove_file(p.join(LIST)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(at(p, e)),
        _ => sync_folder(p)?,
    }
    std::fs::remove_dir_all(p).map_err(|e| at(p, e))
}

/// A log's damaged end can't be told from a write that didn't finish, and is
/// left out when it is opened. But a database never has less than it had.
fn none_shorter(now: &[Kept], data: &Path, here: &Path, last: &Path) -> io::Result<()> {
    let had = list(last)?;
    let since = last.file_name().and_then(|n| n.to_str()).and_then(stamped);
    for k in now {
        let Some(h) = had.iter().find(|h| h.name == k.name && h.transactions > k.transactions) else { continue };
        // An earlier state put back since that backup, by name.
        let put_back = k.name.as_ref().and_then(|n| std::fs::read_to_string(parts::beside(data, ".databases").join(n).join(PUT_BACK)).ok()).and_then(|t| stamped(&t));
        if put_back.is_some() && put_back >= since {
            continue;
        }
        let of = |b: &Path| -> io::Result<Vec<u8>> { parts::Reader::open(&k.name.as_ref().map_or(b.to_path_buf(), |n| b.join("databases").join(n)).join("data"))?.first(256) };
        let first = of(here)?;
        // One made again under its name has other first bytes, but if it isn't encrypted.
        let another = k.name.is_some() && (first.starts_with(&crate::log::header()) || first != of(last)?);
        if !another {
            return Err(bad(format!(
                "{} has {} transactions, and the last backup, {}, has {}: the end of its log is damaged, or an earlier state was put back. No backup is taken and none is deleted. If all is right, take them into a new folder",
                k.name.as_deref().unwrap_or("beenga"), k.transactions, last.display(), h.transactions
            )));
        }
    }
    Ok(())
}

/// A backup in a new folder with the moment for its name, whole by itself:
/// any other can be deleted. Then those older than `days` days are, but
/// never the one just made. Gives its folder, what it holds, and what was deleted.
#[allow(clippy::type_complexity)]
pub fn dated(data: &Path, folder_of: &Path, days: u64, now: SystemTime, look: &Look) -> io::Result<(PathBuf, Vec<Kept>, Vec<PathBuf>)> {
    folder(folder_of)?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(folder_of.join("lock")).map_err(|e| at(folder_of, e))?;
    if lock.try_lock().is_err() {
        return Err(at(folder_of, "another backup is being taken into it"));
    }
    // One that stopped half way, or was half deleted.
    for e in std::fs::read_dir(folder_of)?.flatten() {
        let name = e.file_name();
        let name = name.to_str().unwrap_or("");
        if name.strip_suffix(".making").is_some_and(|n| stamped(n).is_some()) || stamped(name).is_some() && !e.path().join(LIST).exists() {
            erase(&e.path())?;
        }
    }
    let had = dated_there(folder_of)?;
    let place = folder_of.join(stamp(now));
    if place.exists() {
        return Err(at(&place, "there is a backup of this second already"));
    }
    let making = parts::beside(&place, ".making");
    let mut done = backup_like(data, &making, look, had.last().map(|l| l.1.as_path()));
    if done.is_err() && !had.is_empty() {
        // The earlier one's files may be what is wrong: everything copied anew.
        erase(&making)?;
        done = backup_like(data, &making, look, None);
    }
    let whole = done.and_then(|k| had.last().map_or(Ok(()), |l| none_shorter(&k, data, &making, &l.1)).map(|()| k));
    let kept = match whole {
        Ok(k) => k,
        Err(e) => {
            let _ = erase(&making);
            return Err(e);
        }
    };
    std::fs::rename(&making, &place).map_err(|e| at(&place, e))?;
    sync_folder(folder_of)?;
    let mut gone = Vec::new();
    for (t, p) in had {
        if is_old(t, days, now) {
            erase(&p)?;
            gone.push(p);
        }
    }
    Ok((place, kept, gone))
}

fn is_old(t: SystemTime, days: u64, now: SystemTime) -> bool {
    now.duration_since(t).is_ok_and(|d| d.as_secs() >= days.saturating_mul(86400))
}

/// Delete what a standby put aside more than `days` days ago: folders named
/// `<database>.<moment>`. Gives their names.
pub fn forget_aside(dir: &Path, days: u64, now: SystemTime) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r.map_err(|e| at(dir, e))?,
    };
    let mut gone = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.split('.').nth(1).and_then(stamped).is_some_and(|t| is_old(t, days, now)) {
            std::fs::remove_dir_all(e.path()).map_err(|x| at(&e.path(), x))?;
            gone.push(name);
        }
    }
    Ok(gone)
}

/// Bring one database out of a backup, to a new folder. It is opened and
/// checked first, and what was brought after.
pub fn bring(from: &Path, name: Option<&str>, to: &Path, look: &Look) -> io::Result<Kept> {
    let all = list(from)?;
    let want = all.iter().find(|k| k.name.as_deref() == name).ok_or_else(|| at(from, format!("there is no database {} in this backup", name.unwrap_or("beenga"))))?;
    let had = one_of(from, want, look)?;
    if to.exists() {
        return Err(at(to, "something is there already"));
    }
    let src = within(from, &want.name).join("data");
    let (part, start, _) = read(&want.name, &src, look)?;
    put(&src, &part, start, to, None, look)?;
    let got = check(want.name.clone(), &to.join("data"), look).map_err(|e| at(to, e))?;
    if got != had {
        return Err(at(to, "what was brought isn't what is in the backup: the disk may be failing"));
    }
    Ok(got)
}

/// Beside a database's data file once it was put back: when. It may have less
/// than the last backup before that.
const PUT_BACK: &str = "put-back";

pub fn mark_put_back(folder: &Path, now: SystemTime) -> io::Result<()> {
    let mut f = make(&folder.join(PUT_BACK))?;
    f.write_all(stamp(now).as_bytes())?;
    f.sync_all()?;
    sync_folder(folder)
}

/// Put a backup back as a new data file, with its other databases beside it.
/// Nothing may be there. The backup is opened and checked first, and what was
/// put back after.
pub fn restore(from: &Path, data: &Path, look: &Look) -> io::Result<Vec<Kept>> {
    for end in ["", ".parts", ".base", ".pages", ".databases", ".new", ".restoring"] {
        let p = parts::beside(data, end);
        if p.exists() {
            return Err(at(&p, "something is there already: a backup is put back only where nothing is"));
        }
    }
    let had = check_backup(from, look)?;
    let home = parts::beside(data, ".restoring");
    folder(&home)?;
    let place = |n: &Option<String>| n.as_ref().map_or(home.clone(), |n| home.join("databases").join(n));
    for k in &had {
        let src = k.name.as_ref().map_or(from.to_path_buf(), |n| from.join("databases").join(n));
        let (part, start, _) = read(&k.name, &src.join("data"), look)?;
        put(&src.join("data"), &part, start, &place(&k.name), None, look)?;
        let got = check(k.name.clone(), &place(&k.name).join("data"), look).map_err(|e| at(&home, e))?;
        if got != *k {
            return Err(at(&home, "what was put back isn't what is in the backup: the disk may be failing"));
        }
    }
    // The main database's own name last: until then there is no data file.
    for (a, b) in [("databases", ".databases"), ("data.parts", ".parts"), ("data.base", ".base"), ("data", "")] {
        if home.join(a).exists() {
            std::fs::rename(home.join(a), parts::beside(data, b))?;
        }
    }
    std::fs::remove_dir(&home)?;
    if let Some(p) = data.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_folder(p)?;
    }
    Ok(had)
}
