//! Old history deleted.
//!
//! `data.base` is a page file that is never written to again: every row at one
//! place in the log. It stands for all of the log before that place, whose
//! parts can then be deleted. What must hold at every moment, so that nothing
//! committed can be lost: from the place where the base ends, the whole log
//! is there. So the base is made and checked first, takes its name next, and
//! only then are parts deleted, the oldest first.

use crate::db::{Db, Paging};
use crate::log::{frame_hash, Hash, Log, LogError, Mark, Medium};
use crate::pages;
use crate::parts::{self, Start};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What opens the owner's files: nothing for plain ones, or the keys.
#[derive(Clone, Default)]
pub struct Look(pub Option<Vec<u8>>);

impl Look {
    /// The log in `m`: from its start, or from the place `hint` names.
    pub fn medium(&self, mut m: Box<dyn Medium + Send>, hint: Option<&[u8]>) -> io::Result<Box<dyn Medium + Send>> {
        #[cfg(feature = "crypto")]
        {
            use crate::sealed::{is_sealed, Keys, Sealed};
            let Some(kb) = &self.0 else {
                return if is_sealed(&m.read_part(0, 8)?) { Err(io::Error::other("it is encrypted: give its key file in SERVER_KEYS")) } else { Ok(m) };
            };
            let k = Keys::from_bytes(kb)?;
            Ok(match hint {
                Some(h) => Box::new(Sealed::open_at(m, &k, h)?),
                None => Box::new(Sealed::open(m, &k)?),
            })
        }
        #[cfg(not(feature = "crypto"))]
        {
            let _ = (hint, m.read_part(0, 1)?);
            Ok(m)
        }
    }

    pub fn pages(&self) -> io::Result<pages::Keys> {
        #[cfg(feature = "crypto")]
        if let Some(kb) = &self.0 {
            return Ok(pages::Keys::sealed(crate::sealed::Keys::from_bytes(kb)?));
        }
        Ok(pages::Keys::plain())
    }
}

fn at(p: &Path, e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", p.display()))
}

pub(crate) fn path_of(data: &Path) -> PathBuf {
    parts::beside(data, ".base")
}

/// The first byte of the log's files that opening at `m` reads, after its header.
pub(crate) fn needs(m: &Mark) -> u64 {
    // A sealed log is read from its last record on: see `Sealed::mark`.
    match m.hint.get(16..24) {
        Some(d) => u64::from_le_bytes(d.try_into().expect("eight")),
        None if m.entries == 0 => 0,
        None => m.len.saturating_sub(32),
    }
}

/// A log's bytes as they were at one moment, from byte `from` on. What is
/// changed of it is changed in memory only.
#[derive(Clone)]
pub(crate) struct Past {
    first: Vec<u8>,
    pub from: u64,
    pub bytes: Vec<u8>,
}

impl Medium for Past {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.read_part(0, usize::MAX)
    }
    fn read_part(&mut self, at: u64, max: usize) -> io::Result<Vec<u8>> {
        if let Some(b) = (at as usize).checked_add(max).and_then(|to| self.first.get(at as usize..to)) {
            return Ok(b.to_vec());
        }
        let Some(i) = at.checked_sub(self.from) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("the log from byte {at} isn't here: what there is starts at byte {}", self.from)));
        };
        let i = (i as usize).min(self.bytes.len());
        Ok(self.bytes[i..i + (self.bytes.len() - i).min(max)].to_vec())
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.bytes.extend(bytes);
        Ok(())
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.bytes.truncate(len.checked_sub(self.from).ok_or_else(|| io::Error::other("cut back before what is here"))? as usize);
        Ok(())
    }
}

/// The log now, from byte `from`. The server may be writing it: whoever opens
/// what this gives tries again if its end looks like damage. Also its newest
/// part, as it is there, and where that starts.
pub(crate) fn past(data: &Path, from: u64) -> io::Result<(Past, Newest)> {
    let mut f = File::open(data).map_err(|e| at_kind(data, e))?;
    let s = Start::read(&mut f)?;
    f.seek(SeekFrom::Start(0))?;
    let mut part = Vec::new();
    f.read_to_end(&mut part)?;
    // The zeros after the log are space prepared for it. Its last bytes are
    // a hash or a seal, which may end in a few of its own.
    let end = part.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1) + 64;
    part.truncate(end);
    let mut bytes = if from < s.base { parts::read_older(data, from, s.base)? } else { Vec::new() };
    bytes.extend_from_slice(part.get((from.max(s.base) - s.shift) as usize..).unwrap_or_default());
    // Of a log never cut, they are where they always were.
    let first = if s.base == 0 { part[..part.len().min(4096)].to_vec() } else { s.first.clone() };
    Ok((Past { first, from, bytes }, Newest { part, start: s.base }))
}

fn at_kind(p: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", p.display()))
}

pub(crate) struct Newest {
    pub part: Vec<u8>,
    pub start: u64,
}

/// The place in the log a page file is of. `check`: every block is read.
pub(crate) fn mark_of(path: &Path, look: &Look, check: bool) -> io::Result<Mark> {
    Db::mark_in(path, &look.pages()?, if check { u64::MAX } else { 0 }).map_err(|e| if e.kind() == io::ErrorKind::NotFound { e } else { at(path, e) })
}

/// A database opened from a base, or none, and a log's bytes, to look at. No file is changed.
pub(crate) fn open(base: Option<&Path>, past: Past, look: &Look) -> Result<Db, LogError> {
    let as_log = |e| match e {
        crate::Error::Log(e) => e,
        e => LogError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string())),
    };
    let Some(b) = base else { return Db::open_on(look.medium(Box::new(past), None)?).map(|x| x.0).map_err(as_log) };
    let p = Paging { keys: look.pages()?, check: u64::MAX, every: 0, part: 0, ..Paging::new(b) };
    Db::open_with(p, |hint| look.medium(Box::new(past.clone()), Some(hint))).map(|x| x.0).map_err(as_log)
}

/// Whether what went wrong may be the server writing, cutting or deleting
/// just then.
pub(crate) fn passing(e: &LogError) -> bool {
    match e {
        LogError::Corrupt { .. } => true,
        LogError::Io(e) => matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::NotFound),
        _ => false,
    }
}

/// The database as it is now, from its base if it has one, and what was read.
pub(crate) fn now(data: &Path, look: &Look) -> Result<(Db, Past, Newest), LogError> {
    let base = path_of(data);
    let mut tries = 0;
    loop {
        tries += 1;
        let one = || -> Result<_, LogError> {
            let (b, from) = match mark_of(&base, look, false) {
                Ok(m) => (Some(base.as_path()), needs(&m)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (None, 0),
                Err(e) => return Err(e.into()),
            };
            let (p, newest) = past(data, from)?;
            Ok((open(b, p.clone(), look)?, p, newest))
        };
        match one() {
            Err(e) if tries < 5 && passing(&e) => std::thread::sleep(std::time::Duration::from_millis(50 * tries)),
            r => return r,
        }
    }
}

/// The database in a data file as it is now, to look at. The file isn't written.
pub fn look_at(data: &Path, look: &Look) -> Result<Db, LogError> {
    now(data, look).map(|x| x.0)
}

/// The history that is there: the transactions after the first `before`, whose hash is `head`.
pub struct Story {
    pub before: u64,
    head: Hash,
    pub bodies: Vec<Vec<u8>>,
}

impl Story {
    pub fn transactions(&self) -> u64 {
        self.before + self.bodies.len() as u64
    }
    /// The hash after the first `n` transactions. None if there aren't as
    /// many, or if that far back was deleted.
    pub fn head_at(&self, n: u64) -> Option<Hash> {
        let after = self.bodies.get(..n.checked_sub(self.before)? as usize)?;
        Some(crate::follow::head_after(&self.head, after))
    }
}

pub fn story(data: &Path, look: &Look) -> Result<Story, LogError> {
    let mut tries = 0;
    loop {
        tries += 1;
        let one = || -> Result<Story, LogError> {
            let mark = match mark_of(&path_of(data), look, false) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                r => Some(r?),
            };
            let (p, _) = past(data, mark.as_ref().map_or(0, needs))?;
            Ok(match mark {
                Some(m) => Story { bodies: Log::open_at(look.medium(Box::new(p), Some(&m.hint))?, &m)?.1, before: m.entries, head: m.head },
                None => Story { bodies: Log::open(look.medium(Box::new(p), None)?)?.1, before: 0, head: crate::sha256::sha256(&crate::log::header()) },
            })
        };
        match one() {
            Err(e) if tries < 5 && passing(&e) => std::thread::sleep(std::time::Duration::from_millis(50 * tries)),
            r => return r,
        }
    }
}

/// What `fold` did.
#[derive(Debug, PartialEq)]
pub struct Folded {
    pub transactions: u64,
    /// Parts deleted, and the bytes in them.
    pub parts: u64,
    pub bytes: u64,
}

fn size(p: &Path) -> u64 {
    p.metadata().map_or(0, |m| m.len())
}

fn older(data: &Path) -> io::Result<u64> {
    Ok(parts::listed(data)?.iter().map(|(_, p)| size(p)).sum())
}

/// What there is to do about a database's old history.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Due {
    /// It is no more than is to be kept: `most` bytes, or as much as the rows take.
    Nothing,
    /// The last checkpoint is of a later place than the base: `make` one of that.
    Base,
    /// It isn't: a checkpoint, and with it a cut, comes first.
    Checkpoint,
}

pub fn due(data: &Path, pages: &Path, most: u64, look: &Look) -> io::Result<Due> {
    let rows = size(&path_of(data)).max(size(pages));
    let older = older(data)?;
    if older + size(data) <= most.max(rows) {
        return Ok(Due::Nothing);
    }
    let entries = |p: &Path| match mark_of(p, look, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        r => r.map(|m| m.entries),
    };
    Ok(if older > most.max(rows) && entries(pages)? > entries(&path_of(data))? { Due::Base } else { Due::Checkpoint })
}

/// History up to this many bytes is replayed to compare a new base with it.
const COMPARE: u64 = 64 << 20;

fn making(data: &Path) -> PathBuf {
    parts::beside(data, ".base.making")
}

/// Whether `make` made one, not yet in use.
pub fn is_made(data: &Path) -> bool {
    making(data).exists()
}

/// Make a new base of a database, beside it, of what the last checkpoint
/// wrote to its page file, and check it. It isn't used until `settle`.
/// False: there is nothing it would do away with. The server may run, and
/// this takes little memory however large the database is.
pub fn make(data: &Path, pages: &Path, look: &Look) -> io::Result<bool> {
    // One at a time: another may be at it for a server that was killed since,
    // and would go on writing to what this one makes.
    let lock = parts::beside(data, ".base.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock).map_err(|e| at_kind(&lock, e))?;
    if lock.try_lock().is_err() {
        return Err(at(data, "another process is making a base of it already"));
    }
    // Left by one that was stopped, perhaps before it was checked.
    match std::fs::remove_file(making(data)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(at(&making(data), e)),
        _ => {}
    }
    let mut tries = 0;
    loop {
        tries += 1;
        match make_once(data, pages, look) {
            // Two checkpoints since: blocks still to be copied were written over.
            Err(e) if tries < 5 && matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof) => std::thread::sleep(std::time::Duration::from_millis(100 * tries)),
            r => return r,
        }
    }
}

fn make_once(data: &Path, pages: &Path, look: &Look) -> io::Result<bool> {
    let base = path_of(data);
    let (making, keys) = (making(data), look.pages()?);
    let had = match mark_of(&base, look, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        r => Some(r?),
    };
    let o = match pages::Opened::open(pages, &keys, 0, 0) {
        // Not one checkpoint yet.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        r => r.map_err(|e| at(pages, e))?,
    };
    let (mark, _) = crate::db::hinted(&o.tail, &[]).ok_or_else(|| at(pages, "its catalog can't be read"))?;
    if older(data)? == 0 || mark.entries == 0 || had.as_ref().is_some_and(|h| h.entries >= mark.entries) {
        return Ok(false);
    }
    parts::step(10)?;
    let (mut from, mut to) = (pages::Sending::new(o), pages::Taking::new(&making, &keys)?);
    let blob = loop {
        let p = from.next_piece().map_err(|e| at(pages, e))?.ok_or_else(|| at(pages, "it has no end"))?;
        if let Some(b) = to.take(&p)? {
            break b;
        }
    };
    to.finish(&blob)?;
    parts::step(11)?;
    let mark = mark_of(&making, look, true)?;
    // The log goes on from there: only then can what is before it go.
    let (p, _) = past(data, needs(&mark))?;
    let end = place_after(&p, &mark);
    Log::open_at(look.medium(Box::new(p), Some(&mark.hint))?, &mark).map_err(|e| at(data, e))?;
    // The same rows as the history gives, where that isn't too long to be replayed.
    let from = had.as_ref().map_or(0, needs);
    if let Some(end) = end.filter(|e| e - from <= COMPARE) {
        let (mut p, _) = past(data, from)?;
        p.bytes.truncate((end - from) as usize);
        let replayed = open(had.is_some().then_some(base.as_path()), p, look).map_err(|e| at(data, e))?;
        let same = Db::in_pages(&making, &keys).map_err(|e| at(&making, e))?;
        if Some((mark.entries, mark.head)) != replayed.head() || !replayed.same_as(&same) {
            let _ = std::fs::remove_file(&making);
            return Err(io::Error::other(format!("{}: the page file doesn't hold what the log gives. No history is deleted", data.display())));
        }
    }
    Ok(true)
}

/// The byte of the log's files right after the place `m`, given the log from there on.
fn place_after(p: &Past, m: &Mark) -> Option<u64> {
    if m.hint.is_empty() {
        return Some(m.len);
    }
    let len = u32::from_le_bytes(p.bytes.get(..4)?.try_into().expect("four")) & !(1 << 31);
    Some(needs(m) + len as u64)
}

/// Use the base that was made, and delete the parts of the log that it stands
/// for. Quick. No other database may take this one's place meanwhile.
pub fn settle(data: &Path, pages: &Path, look: &Look) -> io::Result<Folded> {
    let base = path_of(data);
    let mark = mark_of(&making(data), look, false)?;
    parts::step(13)?;
    std::fs::rename(making(data), &base)?;
    parts::step(14)?;
    let home = data.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    crate::backup::sync_folder(home)?;
    // The page file in use may be of an earlier place, and a start needs the log from there.
    let mut from = needs(&mark);
    match mark_of(pages, look, false) {
        Ok(m) => from = from.min(needs(&m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // Being written just now: the next time.
        Err(_) => from = 0,
    }
    let start = Start::read(&mut File::open(data)?)?.base;
    let mut done = Folded { transactions: mark.entries, parts: 0, bytes: 0 };
    let all: Vec<_> = parts::listed(data)?.into_iter().filter(|(b, _)| *b < start).collect();
    for (i, (_, p)) in all.iter().enumerate() {
        // Where the next starts: what they both have is in that one.
        if all.get(i + 1).map_or(start, |n| n.0) > from {
            break;
        }
        parts::step(15)?;
        done.bytes += size(p);
        std::fs::remove_file(p)?;
        done.parts += 1;
    }
    if done.parts > 0 {
        crate::backup::sync_folder(&parts::beside(data, ".parts"))?;
    }
    Ok(done)
}

/// Both, for a database no server has open.
pub fn fold(data: &Path, look: &Look) -> io::Result<Option<Folded>> {
    let pages = parts::beside(data, ".pages");
    if !make(data, &pages, look)? {
        return Ok(None);
    }
    settle(data, &pages, look).map(Some)
}

// ---- A database made of another server's base ---------------------------------------

/// A base as another server sends it: its pieces are hashed, and the last
/// thing sent is the hash.
pub struct Sender {
    pieces: pages::Sending,
    hash: Hash,
    done: bool,
}

impl Sender {
    pub fn new(base: &Path, keys: &pages::Keys) -> io::Result<Sender> {
        let o = pages::Opened::open(base, keys, 0, 0)?;
        Ok(Sender { pieces: pages::Sending::new(o), hash: [0; 32], done: false })
    }

    /// About `most` bytes of pieces. None at all: all were given.
    pub fn next(&mut self, most: usize) -> io::Result<Vec<Vec<u8>>> {
        let (mut out, mut size) = (Vec::new(), 0);
        while size < most && !self.done {
            let p = match self.pieces.next_piece()? {
                Some(p) => {
                    self.hash = frame_hash(&self.hash, &p);
                    p
                }
                None => {
                    self.done = true;
                    [&[HASH][..], &self.hash].concat()
                }
            };
            size += p.len();
            out.push(p);
        }
        Ok(out)
    }
}

const HASH: u8 = 9;

/// The other end: makes a base, and a log that begins where it ends.
pub struct Taker {
    data: PathBuf,
    look: Look,
    pages: pages::Taking,
    hash: Hash,
    blob: Option<Vec<u8>>,
}

impl Taker {
    pub fn is_last(piece: &[u8]) -> bool {
        piece.first() == Some(&HASH)
    }

    /// `data`: a data file to make, in a folder that is there and empty.
    pub fn new(data: &Path, look: &Look) -> io::Result<Taker> {
        Ok(Taker { data: data.into(), pages: pages::Taking::new(&path_of(data), &look.pages()?)?, look: look.clone(), hash: [0; 32], blob: None })
    }

    pub fn take(&mut self, piece: &[u8]) -> io::Result<()> {
        if self.blob.is_some() {
            return Err(io::Error::other("a piece of a base came after its end"));
        }
        self.hash = frame_hash(&self.hash, piece);
        self.blob = self.pages.take(piece)?;
        Ok(())
    }

    /// `last`: the last piece sent. Then the database is there, opened and
    /// every block of it read. Gives its transactions.
    pub fn finish(self, last: &[u8]) -> io::Result<u64> {
        let blob = self.blob.filter(|_| last.split_first() == Some((&HASH, &self.hash[..]))).ok_or_else(|| io::Error::other("the base that came isn't the one that was sent"))?;
        let unread = || io::Error::other("the base that came can't be read");
        let (mark, _) = crate::db::hinted(&blob, &[]).ok_or_else(unread)?;
        let hint = begin_log(&self.data, &mark, &self.look)?;
        let (mark, blob) = crate::db::hinted(&blob, &hint).ok_or_else(unread)?;
        self.pages.finish(&blob)?;
        let db = look_at(&self.data, &self.look).map_err(|e| at(&self.data, e))?;
        if db.head() != Some((mark.entries, mark.head)) {
            return Err(at(&self.data, "what was written isn't what came: the disk may be failing"));
        }
        crate::backup::sync_folder(self.data.parent().unwrap_or(Path::new(".")))?;
        Ok(mark.entries)
    }
}

/// A log that begins at `m`: all it holds of what was before is the last
/// hash. Gives the hint that finds it.
fn begin_log(data: &Path, m: &Mark, look: &Look) -> io::Result<Vec<u8>> {
    use std::io::Write;
    let from = m.len.checked_sub(32).filter(|_| m.entries > 0).ok_or_else(|| at(data, "a base of no transactions"))?;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let mut f = open.open(data).map_err(|e| at(data, e))?;
    let mut hint = Vec::new();
    #[cfg(feature = "crypto")]
    if let Some(kb) = &look.0 {
        use crate::sealed::{Keys, Sealed, HEADER_LEN};
        let mut s = Sealed::create(crate::log::Mem::default(), &Keys::from_bytes(kb)?.public())?;
        s.append(&m.head)?;
        f.write_all(&s.into_inner().bytes)?;
        // Its first record, which starts at that place in the log.
        for n in [0, from, HEADER_LEN as u64] {
            hint.extend(n.to_le_bytes());
        }
    }
    if look.0.is_none() {
        let start = Start::at(from, crate::log::header()).ok_or_else(|| at(data, "a base too near the start of its log"))?;
        f.write_all(&start.header())?;
        f.write_all(&m.head)?;
    }
    f.sync_all()?;
    hint.shrink_to_fit();
    Ok(hint)
}

const MAIN: [&str; 4] = [".pages", ".parts", ".base", ""];

/// Put a database made in the folder `coming` in the place of the one whose
/// data file is `data`, which is put aside in the folder `aside`. Stopped
/// anywhere, the same call later finishes it: `is_half_way` says that it must be.
pub fn put_in_place(data: &Path, coming: &Path, aside: &Path) -> io::Result<()> {
    let home = data.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let (begun, went) = (coming.join("begun"), coming.join("went"));
    let sync = crate::backup::sync_folder;
    if !begun.exists() {
        std::fs::write(&begun, "")?;
        sync(coming)?;
    }
    // Beside what came until all is done: one place, however often it is stopped.
    let before = coming.join("before");
    if !went.exists() {
        std::fs::create_dir_all(&before)?;
        for end in MAIN {
            let p = parts::beside(data, end);
            if p.exists() {
                std::fs::rename(&p, before.join(format!("data{end}")))?;
            }
            parts::step(31)?;
        }
        sync(&before)?;
        sync(home)?;
        parts::step(32)?;
        std::fs::write(&went, "")?;
        sync(coming)?;
    }
    parts::step(33)?;
    for end in MAIN {
        let p = coming.join(format!("data{end}"));
        if p.exists() {
            std::fs::rename(&p, parts::beside(data, end))?;
        }
        parts::step(34)?;
    }
    sync(home)?;
    parts::step(35)?;
    if before.exists() {
        std::fs::rename(&before, aside)?;
        sync(aside.parent().unwrap_or(home))?;
    }
    parts::step(37)?;
    // `begun` last: without `went`, what is in place would be put aside.
    std::fs::remove_file(&begun)?;
    sync(coming)?;
    parts::step(36)?;
    std::fs::remove_dir_all(coming)
}

pub fn is_half_way(coming: &Path) -> bool {
    coming.join("begun").exists()
}
