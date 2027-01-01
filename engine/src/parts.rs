//! The log in more than one file.
//!
//! `data` is the newest part and is always there. Older parts are in
//! `data.parts`, each named for the place in the log where it starts. Places
//! are counted from the first byte ever written, so the log above, and the
//! encryption, know nothing of parts.
//!
//! The first part has no header of its own. Each after it begins with:
//!
//!   magic (8) | where it starts (8) | shift (8) | length (4) | the log's first bytes | hash (32) | zeros
//!
//! Byte `at` of the log is byte `at - shift` of the file. The shift is a whole
//! number of sectors: the log tells an unfinished write from damage by the
//! sectors it was written in. A part starts a little before the end of the one
//! before it: opening at a checkpoint needs those bytes, and so no older part.

use crate::sha256::sha256;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"BEENGAP1";
const FIXED: usize = 8 + 8 + 8 + 4;
/// No log's own header is as long as this.
const MOST_FIRST: usize = 1 << 16;
const SECTOR: u64 = 512;

fn bad(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.into())
}

/// Where a log's files are, beside the newest part's.
pub(crate) fn beside(path: &Path, end: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(end);
    p.into()
}

/// What a part says of itself.
#[derive(Clone, Default, Debug, PartialEq)]
pub(crate) struct Start {
    /// The place in the log of its first byte.
    pub base: u64,
    pub shift: u64,
    /// The log's first bytes, copied. Empty in the first part.
    pub first: Vec<u8>,
}

impl Start {
    pub fn at(base: u64, first: Vec<u8>) -> Option<Start> {
        let head = (FIXED + first.len() + 32) as u64;
        // Nothing is gained by cutting so early, and there is no room for the header.
        let shift = base.checked_sub(head)? / SECTOR * SECTOR;
        (shift > 0 && first.len() <= MOST_FIRST).then_some(Start { base, shift, first })
    }

    /// The bytes before the log's own.
    pub fn header(&self) -> Vec<u8> {
        let mut h = MAGIC.to_vec();
        h.extend(self.base.to_le_bytes());
        h.extend(self.shift.to_le_bytes());
        h.extend((self.first.len() as u32).to_le_bytes());
        h.extend(&self.first);
        let hash = sha256(&h);
        h.extend(hash);
        h.resize((self.base - self.shift) as usize, 0);
        h
    }

    pub fn read(file: &mut File) -> io::Result<Start> {
        let mut take = |n: usize| -> io::Result<Vec<u8>> {
            let mut b = Vec::new();
            file.by_ref().take(n as u64).read_to_end(&mut b)?;
            Ok(b)
        };
        let mut h = take(FIXED)?;
        if !h.starts_with(MAGIC) {
            return Ok(Start::default());
        }
        if h.len() < FIXED {
            return Err(bad("a part of the log is cut short in its header"));
        }
        let eight = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().expect("eight"));
        let (base, shift, n) = (eight(8), eight(16), u32::from_le_bytes(h[24..28].try_into().expect("four")) as usize);
        if n > MOST_FIRST {
            return Err(bad("the header of a part of the log is damaged"));
        }
        h.extend(take(n + 32)?);
        let whole = h.len() == FIXED + n + 32 && sha256(&h[..FIXED + n])[..] == h[FIXED + n..];
        let start = Start { base, shift, first: h.get(FIXED..FIXED + n).unwrap_or_default().to_vec() };
        if !whole || Start::at(base, start.first.clone()).as_ref() != Some(&start) {
            return Err(bad("the header of a part of the log is damaged"));
        }
        let mut rest = Vec::new();
        file.take(base - shift - h.len() as u64).read_to_end(&mut rest)?;
        if rest.iter().any(|b| *b != 0) {
            return Err(bad("the header of a part of the log is damaged"));
        }
        Ok(start)
    }
}

/// The parts there are in the folder, in order: where each says it starts, by its name.
pub(crate) fn listed(path: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let entries = match std::fs::read_dir(beside(path, ".parts")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r?,
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e?;
        let name = e.file_name();
        if let Some(n) = name.to_str().filter(|n| n.len() == 20 && n.bytes().all(|b| b.is_ascii_digit())) {
            out.push((n.parse().map_err(|_| bad(format!("{n}: no part of a log has that name")))?, e.path()));
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) fn name(path: &Path, base: u64) -> PathBuf {
    beside(path, ".parts").join(format!("{base:020}"))
}

/// The log's bytes from `at` up to `to`, all of them in older parts: `to` is
/// where the newest starts, or before it.
pub(crate) fn read_older(path: &Path, mut at: u64, to: u64) -> io::Result<Vec<u8>> {
    let older: Vec<_> = listed(path)?.into_iter().filter(|(b, _)| *b < to).collect();
    let mut out = Vec::new();
    while at < to {
        let gone = || io::Error::new(io::ErrorKind::NotFound, format!("the log from byte {at} isn't here: an older part is missing from {}", beside(path, ".parts").display()));
        let i = older.iter().rposition(|(b, _)| *b <= at).ok_or_else(gone)?;
        let upto = older.get(i + 1).map_or(to, |(b, _)| (*b).min(to));
        let (base, p) = &older[i];
        let mut f = File::open(p)?;
        let s = Start::read(&mut f).map_err(|e| bad(format!("{}: {e}", p.display())))?;
        if s.base != *base {
            return Err(bad(format!("{}: this part starts at byte {}", p.display(), s.base)));
        }
        f.seek(SeekFrom::Start(at - s.shift))?;
        let had = out.len();
        f.take(upto - at).read_to_end(&mut out)?;
        if (out.len() - had) as u64 != upto - at {
            // It is short, or the one after it is missing.
            at += (out.len() - had) as u64;
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("the log from byte {at} isn't here: {} ends there, and the next part starts at byte {upto}", p.display())));
        }
        at = upto;
    }
    Ok(out)
}

/// Reads a log's bytes by their places, whichever part they are in. Nothing is written.
pub(crate) struct Reader {
    path: PathBuf,
    file: File,
    start: Start,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Reader> {
        let mut file = File::open(path)?;
        let start = Start::read(&mut file)?;
        Ok(Reader { path: path.to_path_buf(), file, start })
    }
    /// The log's first bytes, without an older part. Fewer if there are fewer at hand.
    pub fn first(&mut self, n: usize) -> io::Result<Vec<u8>> {
        if self.start.base == 0 {
            return self.read(0, n as u64);
        }
        Ok(self.start.first[..self.start.first.len().min(n)].to_vec())
    }
    /// Up to `n` bytes from byte `at`.
    pub fn read(&mut self, at: u64, n: u64) -> io::Result<Vec<u8>> {
        let to = at + n;
        let mut out = if at < self.start.base { read_older(&self.path, at, to.min(self.start.base))? } else { Vec::new() };
        let at = at + out.len() as u64;
        if at < to {
            self.file.seek(SeekFrom::Start(at - self.start.shift))?;
            (&mut self.file).take(to - at).read_to_end(&mut out)?;
        }
        Ok(out)
    }
}

/// The whole log, from every part. Nothing is written, so this can run while
/// the server does: the newest part is opened first, and what comes before it
/// is in the folder by then.
pub fn read_whole(path: &Path) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let s = Start::read(&mut f)?;
    newest(path, &mut f, s.base)?;
    let mut out = read_older(path, 0, s.base)?;
    f.seek(SeekFrom::Start(s.base - s.shift))?;
    f.read_to_end(&mut out)?;
    Ok(out)
}

/// Refuse a file under the newest part's name that isn't the newest: one that
/// goes on is in the folder. Opened, it would be the database as it was.
fn newest(path: &Path, file: &mut File, base: u64) -> io::Result<()> {
    for (b, p) in listed(path)?.into_iter().filter(|(b, _)| *b >= base) {
        let mut other = File::open(&p)?;
        if b == base && same(file, &other)? {
            continue; // a cut that isn't done, or is being made
        }
        if b > base || !begins_with(file, &mut other)? {
            return Err(bad(format!("{} isn't the newest part of its log: {} goes on from it, or is of another log. If it is the whole log joined again, move the folder away", path.display(), p.display())));
        }
    }
    Ok(())
}

/// A name left in the folder by a cut that didn't finish: another name for
/// the newest part, or a copy of it as it was. Taken away. Anything else there
/// that starts as late as the newest part is an error.
pub(crate) fn tidy(path: &Path, file: &mut File, base: u64) -> io::Result<()> {
    let p = name(path, base);
    if File::open(&p).is_ok_and(|other| same(file, &other).unwrap_or(false)) {
        std::fs::remove_file(&p)?;
    }
    newest(path, file, base)?;
    // What is left there of this base is a copy of it as it was.
    if p.exists() {
        std::fs::remove_file(&p)?;
    }
    Ok(())
}

#[cfg(unix)]
fn same(a: &File, b: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}
#[cfg(not(unix))]
fn same(_: &File, _: &File) -> io::Result<bool> {
    Ok(false)
}

/// Whether `file` begins with all that `other` holds, but for zeros at its end.
fn begins_with(file: &mut File, other: &mut File) -> io::Result<bool> {
    let (mut a, mut b) = (Vec::new(), Vec::new());
    other.seek(SeekFrom::Start(0))?;
    other.read_to_end(&mut b)?;
    b.truncate(b.iter().rposition(|x| *x != 0).map_or(0, |i| i + 1));
    file.seek(SeekFrom::Start(0))?;
    file.take(b.len() as u64).read_to_end(&mut a)?;
    Ok(!b.is_empty() && a == b)
}

type Hook = Box<dyn FnMut(u8) -> io::Result<()>>;
thread_local!(static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) });

/// For tests: called before each step of a cut made by this thread. An error
/// it gives is the step's.
#[doc(hidden)]
pub fn on_cut(f: Option<Hook>) {
    HOOK.with(|h| *h.borrow_mut() = f);
}

pub(crate) fn step(n: u8) -> io::Result<()> {
    HOOK.with(|h| h.borrow_mut().as_mut().map_or(Ok(()), |f| f(n)))
}
