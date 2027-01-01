//! The log on disk: the record everything else is rebuilt from.
//!
//! A 16-byte header, then
//! one frame per committed transaction:
//!
//!   length (4) | length again, scrambled (4) | body | hash (32)
//!
//! The hash is SHA-256 of the previous frame's hash and the body, so a frame
//! that is damaged, missing or out of order breaks the chain. The length is
//! kept twice so that a damaged length isn't mistaken for an unfinished write.
//!
//! Opening reads every frame. A broken frame at the very end is what a crash
//! during a write leaves, so it is cut off and reported. A broken frame with
//! more after it is damage, and opening fails without touching the file.
//!
//! With group commit several frames are written at once, over space filled with
//! zeros before (`Space`), and the disk may keep any sectors of that write and
//! lose the others. So a frame written together with the one before it says so,
//! by `JOINED` in its length. One without it was written after everything before
//! it was synced: a broken frame with such a one after it is damage. With none
//! after it, and a sector of it still zeros, it is an unfinished write.

use crate::parts::{self, Start};
use crate::sha256::sha256;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

pub const MAGIC: &[u8; 8] = b"BEENGAE1";
pub const HEADER_LEN: usize = 16;
/// The largest one transaction may be when written.
pub const MAX_FRAME: u32 = 1 << 28;
const LEN_SCRAMBLE: u32 = 0xA5C3_5A3C;
/// In both lengths of a frame, or of a sealed record: written together with the one before it.
pub(crate) const JOINED: u32 = 1 << 31;
/// The least a disk writes whole.
const SECTOR: u64 = 512;
pub const FRAME_OVERHEAD: usize = 40;

pub type Hash = [u8; 32];

/// Where the bytes go. A file in real use, something that fails on purpose in tests.
pub trait Medium {
    fn read_all(&mut self) -> io::Result<Vec<u8>>;
    /// Up to `max` bytes from byte `at`.
    fn read_part(&mut self, at: u64, max: usize) -> io::Result<Vec<u8>> {
        let all = self.read_all()?;
        let from = (at as usize).min(all.len());
        Ok(all[from..from + (all.len() - from).min(max)].to_vec())
    }
    /// Everything from byte `at`. `hint` is what `mark` gave at a moment the
    /// medium ended at or after `at`; it lets a medium that can't seek by
    /// plain bytes (the sealed file) start near `at`.
    fn read_tail(&mut self, at: u64, _hint: &[u8]) -> io::Result<Vec<u8>> {
        self.read_part(at, usize::MAX)
    }
    /// What `read_tail` needs to find the end of the medium as it is now.
    fn mark(&self) -> Vec<u8> {
        Vec::new()
    }
    /// Add bytes at the end and make them safe against a crash, unless
    /// writing and syncing were handed to a `Group` (group commit): then
    /// they are in the file only once the group's `wait` covers them.
    fn append(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn truncate(&mut self, len: u64) -> io::Result<()>;
    /// From now on, appends are only handed over; a `Group` writes and
    /// syncs, for many commits at once. None if this medium has no file.
    fn group(&mut self) -> Option<Arc<Group>> {
        None
    }
    /// The `Group` writing and syncing were handed to, if they were.
    fn handed(&self) -> Option<Arc<Group>> {
        None
    }
    /// Go on in a new file that starts at byte `from`, near the end, and keeps
    /// the first `first` bytes too. Not if this medium can't, or not now. After an error the medium is as it was, or takes
    /// nothing more.
    fn cut(&mut self, _from: u64, _first: usize) -> io::Result<bool> {
        Ok(false)
    }
    /// The bytes in the newest of its files, what is handed over among them; 0
    /// if it can't be cut.
    fn part(&self) -> u64 {
        0
    }
    /// The bytes `n` more take in the file.
    fn room(&self, n: usize) -> usize {
        n
    }
    /// What is in it, from the first byte, for a follower to be sent.
    /// None if it isn't kept in a file.
    fn tail(&self) -> Option<Box<dyn crate::follow::Tail>> {
        self.tail_at(0, &[]).map(|t| t.0)
    }
    /// The same from byte `at` on, or from a little before it: from where is
    /// given too. `hint`: as `mark` gave it, or empty for the start.
    fn tail_at(&self, _at: u64, _hint: &[u8]) -> Option<(Box<dyn crate::follow::Tail>, u64)> {
        None
    }
    /// Make everything written so far safe now, even with a `Group`.
    fn sync_now(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// So many appends follow at once: what they all need can be fetched
    /// together. What an earlier call fetched is not used any more.
    fn expect(&mut self, _appends: usize) -> io::Result<()> {
        Ok(())
    }
}

/// Group commit: commits hand their entries over under the database's lock,
/// then wait here, outside it, until the entries are in the file and a sync
/// covers them. One waiter writes and syncs for every entry handed over by
/// then, so neither the write nor the sync is paid under the database's lock.
pub struct Group {
    /// The file it writes to now: a cut puts another in its place.
    to: std::sync::Mutex<Arc<Place>>,
    flush: Flush,
    /// Where the file ends once everything handed over or queued is written.
    written: std::sync::atomic::AtomicU64,
    /// The same, without what is only queued.
    handed: std::sync::atomic::AtomicU64,
    /// Transactions not yet hashed, sealed or handed over, in order.
    queue: std::sync::Mutex<Vec<Vec<u8>>>,
    /// Who makes entries of what is queued.
    late: std::sync::OnceLock<std::sync::Weak<dyn Late>>,
    /// Entries handed over and not yet in the file, in order.
    pending: std::sync::Mutex<Vec<u8>>,
    /// Bytes known to be synced, whether a sync is under way, and whether
    /// one failed: after that nothing written since can be promised.
    state: std::sync::Mutex<(u64, bool, bool)>,
    done: std::sync::Condvar,
    /// The second of `state`, for those who look without its lock.
    at_it: std::sync::atomic::AtomicBool,
    /// How far the file is written, for those who look without `state`.
    into: std::sync::atomic::AtomicU64,
    /// A write failed: the third of `state`, for the same.
    bad: std::sync::atomic::AtomicBool,
    /// With `Flush::Later`: it waits for the thread that writes.
    left: std::sync::atomic::AtomicBool,
    /// Syncs made, for checks.
    pub syncs: std::sync::atomic::AtomicU64,
    /// Transactions ever queued.
    count: std::sync::atomic::AtomicU64,
    /// Whether a sync waits for more of them. Only whoever writes has it.
    gather: std::sync::Mutex<Gather>,
}

/// So many syncs are timed with waiting, and so many without.
const TIMED: u32 = 16;
/// Then the better way is kept for so many, and both are timed again.
const KEPT: u32 = 480;
/// The longest a sync waits, however slow the disk.
const HELD: std::time::Duration = std::time::Duration::from_millis(5);

/// A disk makes one sync at a time. Clients that commit again and again fall
/// into two halves: one waits for its sync while the other fills the next. If
/// a sync waits until all are there, each is for twice as many. That pays only
/// if they are back sooner than a sync takes. Whether they are is not guessed:
/// both ways are timed, and it waits only where that made a tenth more commits.
#[derive(Default)]
struct Gather {
    on: bool,
    /// How many transactions the last sync covered, of all ever queued.
    covered: u64,
    /// How many are at it: those of the last sync, and those that came during it.
    people: u64,
    /// When the last sync ended, and how long it took.
    ended: Option<std::time::Instant>,
    took: std::time::Duration,
    /// Syncs since the way was last chosen, since when, and what was covered then.
    turns: u32,
    from: Option<(std::time::Instant, u64)>,
    /// Commits a second without waiting, once timed; and whether a way is kept.
    without: Option<f64>,
    kept: bool,
}

impl Gather {
    /// What a sync that is about to begin waits for: so many ever queued, or
    /// this moment. None: it begins.
    fn wants(&self) -> Option<(u64, std::time::Instant)> {
        let ended = self.ended.filter(|_| self.on && self.people > 1)?;
        Some((self.covered + self.people, ended + self.took.min(HELD)))
    }

    /// A sync that began at `began` has ended `now`. It covered `covered` of
    /// all transactions, and `count` are there now.
    fn made(&mut self, began: std::time::Instant, now: std::time::Instant, covered: u64, count: u64) {
        let quiet = self.ended.is_none_or(|e| began.saturating_duration_since(e) > self.took * 4);
        self.people = covered.saturating_sub(self.covered) + count.saturating_sub(covered);
        (self.covered, self.took, self.ended) = (covered, now - began, Some(now));
        // With no one to wait for, or after a pause, there is nothing to compare.
        if quiet || self.people < 2 {
            (self.on, self.turns, self.from, self.without, self.kept) = (false, 0, Some((now, covered)), None, false);
            return;
        }
        self.turns += 1;
        if self.turns < if self.kept { KEPT } else { TIMED } {
            return;
        }
        let rate = self.from.map_or(0.0, |(t, n)| (covered - n) as f64 / (now - t).as_secs_f64().max(1e-9));
        (self.on, self.without, self.kept) = match self.without {
            _ if self.kept => (false, None, false),
            None => (true, Some(rate), false),
            Some(w) => (rate > w * 1.1, None, true),
        };
        (self.turns, self.from) = (0, Some((now, covered)));
    }
}

thread_local! {
    /// Where the last transaction this thread queued ends in its log.
    static QUEUED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Where the transaction this thread queued since it last asked ends in its
/// log; 0 if it queued none. What others queued meanwhile isn't in it.
pub fn queued() -> u64 {
    QUEUED.replace(0)
}

/// A file being written to. Byte `at` of the log is byte `at - shift` of it,
/// and `space` counts bytes of the file.
struct Place {
    file: File,
    space: Arc<Space>,
    shift: u64,
}

/// Hashes and seals what is queued with a `Group`, and hands it over, in order.
pub trait Late: Send + Sync {
    fn settle(&self) -> io::Result<()>;
}

impl Group {
    /// Queue one transaction: `size` is what its entry will take in the file.
    /// The hash of an entry needs the one before it, so they are made one
    /// after another; but not under the database's lock.
    fn queue(&self, body: Vec<u8>, size: u64) -> io::Result<()> {
        // Counted before anyone can take it: one handed over first would be counted twice,
        // and waits would be for bytes that never come.
        let mut q = self.queue.lock().map_err(|_| io::Error::other("a write of the log failed"))?;
        q.push(body);
        // `queue` is held: no one else's comes in between.
        QUEUED.set(self.written.fetch_add(size, std::sync::atomic::Ordering::SeqCst) + size);
        self.count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Nothing written from here on can be promised.
    fn fail(&self) {
        self.bad.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut st) = self.state.lock() {
            st.2 = true;
        }
    }

    /// Where the file ends, counting what is handed over and not yet in it.
    pub fn written(&self) -> u64 {
        self.written.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether a commit is safe only after a sync.
    pub fn waits_for_disk(&self) -> bool {
        self.flush.waits()
    }

    /// Whether waiting for `upto` means waiting for the disk.
    pub fn slow(&self, upto: u64) -> bool {
        self.flush.waits() && self.synced() < upto
    }

    /// How far the file is known to be synced.
    pub fn synced(&self) -> u64 {
        self.state.lock().map(|s| s.0).unwrap_or(0)
    }

    /// Hand bytes over: they are in the file once a `wait` covers them.
    fn hand(&self, bytes: &[u8]) -> io::Result<()> {
        let mut p = self.pending.lock().map_err(|_| {
            // Before anyone tries to cut the file back, which waits here.
            self.fail();
            io::Error::other("a write of the log failed")
        })?;
        let at = p.len();
        p.extend_from_slice(bytes);
        // Written with what is there already: neither is safe before the other.
        if at > 0 && bytes.len() >= 8 {
            p[at + 3] ^= (JOINED >> 24) as u8;
            p[at + 7] ^= (JOINED >> 24) as u8;
        }
        let end = self.handed.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::SeqCst) + bytes.len() as u64;
        self.written.fetch_max(end, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Before a sync: wait for those who are about to commit, if that pays.
    fn hold(&self) {
        let wants = if self.flush.waits() { self.gather.lock().ok().and_then(|g| g.wants()) } else { None };
        if let Some((all, until)) = wants {
            while self.count.load(std::sync::atomic::Ordering::Relaxed) < all && std::time::Instant::now() < until {
                std::thread::yield_now();
            }
        }
    }

    /// Wait until the first `upto` bytes are in the file and synced, writing
    /// and syncing them if no one else is.
    pub fn wait(&self, upto: u64) -> io::Result<()> {
        // Held to the end: if the database goes meanwhile, its log is closed here, after the last write.
        let late = self.late.get().and_then(|l| l.upgrade());
        let mut st = self.state.lock().map_err(|_| io::Error::other("a sync failed"))?;
        let mut looked = false;
        loop {
            if st.2 {
                return Err(io::Error::other("an earlier sync of the log failed: what was written since may not be on disk"));
            }
            if st.0 >= upto {
                return Ok(());
            }
            if !st.1 {
                st.1 = true;
                self.at_it.store(true, std::sync::atomic::Ordering::Release);
                drop(st);
                self.hold();
                let (began, covered) = (std::time::Instant::now(), self.count.load(std::sync::atomic::Ordering::Relaxed));
                let made = late.as_ref().map_or(Ok(()), |l| l.settle());
                // What is handed over, and where the file ends with it, taken
                // together: nothing can be handed over in between.
                let taken = self.pending.lock().map(|mut p| (std::mem::take(&mut *p), self.handed.load(std::sync::atomic::Ordering::SeqCst)));
                let (r, target) = match taken {
                    _ if made.is_err() => (made, 0),
                    Ok((bytes, target)) => (self.write_out(&bytes, target - bytes.len() as u64), target),
                    Err(_) => (Err(io::Error::other("a write of the log failed")), 0),
                };
                self.syncs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let (true, Ok(mut g)) = (self.flush.waits(), self.gather.lock()) {
                    g.made(began, std::time::Instant::now(), covered, self.count.load(std::sync::atomic::Ordering::Relaxed));
                }
                st = self.state.lock().map_err(|_| io::Error::other("a sync failed"))?;
                st.1 = false;
                self.at_it.store(false, std::sync::atomic::Ordering::Release);
                match r {
                    Ok(()) => {
                        st.0 = st.0.max(target);
                        self.into.store(st.0, std::sync::atomic::Ordering::Release);
                    }
                    Err(_) => {
                        st.2 = true;
                        self.bad.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                self.done.notify_all();
                continue;
            }
            // A write that doesn't wait for the disk is done sooner than a
            // thread sleeps and is woken.
            if !self.flush.waits() && !looked {
                looked = true;
                drop(st);
                crate::latch::soon(|| (!self.at_it.load(std::sync::atomic::Ordering::Acquire)).then_some(()));
                st = self.state.lock().map_err(|_| io::Error::other("a sync failed"))?;
                continue;
            }
            looked = false;
            st = self.done.wait(st).map_err(|_| io::Error::other("a sync failed"))?;
        }
    }
}

/// The most that is answered and not yet written, with `Flush::Later`.
const LEFT: u64 = 16 << 20;
/// How long commits gather before they are written, with `Flush::Later`.
const GATHER: std::time::Duration = std::time::Duration::from_millis(1);

/// Logs with something for the thread that writes them later.
static LATER: (std::sync::Mutex<Vec<Arc<Group>>>, std::sync::Condvar) = (std::sync::Mutex::new(Vec::new()), std::sync::Condvar::new());

fn write_later() {
    loop {
        let some = {
            let mut l = LATER.0.lock().unwrap_or_else(|e| e.into_inner());
            while l.is_empty() {
                l = LATER.1.wait(l).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut *l)
        };
        std::thread::sleep(GATHER);
        for g in some {
            // Cleared first: what is queued from here on puts it in the list again.
            g.left.store(false, std::sync::atomic::Ordering::SeqCst);
            // If it fails, the next commit waits, and hears of it.
            let _ = g.wait(g.written());
        }
    }
}

impl Group {
    /// With `Flush::Later`: leave writing the log as far as `upto` to a thread
    /// of its own. False if it has to be waited for: any other `Flush`, a
    /// write that failed, or too much left already.
    pub fn leave(self: &Arc<Self>, upto: u64) -> bool {
        use std::sync::atomic::Ordering::{Acquire, SeqCst};
        if self.flush != Flush::Later || self.bad.load(SeqCst) || upto.saturating_sub(self.into.load(Acquire)) > LEFT {
            return false;
        }
        if !self.left.load(SeqCst) && !self.left.swap(true, SeqCst) {
            static WRITES: std::sync::Once = std::sync::Once::new();
            WRITES.call_once(|| drop(std::thread::spawn(write_later)));
            LATER.0.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::clone(self));
            LATER.1.notify_one();
        }
        true
    }

    fn to(&self) -> Arc<Place> {
        self.to.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Only the one waiter that leads calls this, so writes never cross.
    /// `at` is where the file ends without them.
    fn write_out(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        let to = self.to();
        let at = at - to.shift;
        let end = at + bytes.len() as u64;
        if !bytes.is_empty() {
            to.space.reach(end);
            write_at(&to.file, bytes, at)?;
        }
        sync_added(&to.file, self.flush)?;
        Space::keep_ahead(&to.space, end);
        Ok(())
    }
}

fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, bytes, at);
    #[cfg(not(unix))]
    {
        let mut f = file;
        f.seek(SeekFrom::Start(at))?;
        f.write_all(bytes)
    }
}

/// Space after the end of the log, filled with zeros and synced before it is
/// needed. A commit then writes over it, and its sync has no new size and no
/// new place in the file to write down as well, which on Linux took most of
/// its time. The space is cut off when the log is closed, and by
/// the next open after a crash.
struct Space {
    /// The log's file opened a second time: a sync that fails here must not
    /// use up the error the log's own sync has to hear. None: never prepare.
    file: Option<File>,
    state: std::sync::Mutex<Ahead>,
    idle: std::sync::Condvar,
}

struct Ahead {
    /// The file is filled up to here: with the log, then zeros.
    ready: u64,
    /// A thread is filling what comes after `ready`.
    busy: bool,
    off: bool,
    step: u64,
}

const FIRST_STEP: u64 = 1 << 20;
const MOST_STEP: u64 = 16 << 20;

impl Space {
    fn new(file: Option<File>, end: u64) -> Arc<Space> {
        let off = file.is_none();
        Arc::new(Space { file, state: std::sync::Mutex::new(Ahead { ready: end, busy: false, off, step: FIRST_STEP }), idle: Default::default() })
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Ahead> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// With no one filling.
    fn still(&self) -> std::sync::MutexGuard<'_, Ahead> {
        let mut a = self.lock();
        while a.busy {
            a = self.idle.wait(a).unwrap_or_else(|e| e.into_inner());
        }
        a
    }
    /// Before a write that ends at `end`: whoever fills that part has finished,
    /// so zeros never land on the log.
    fn reach(&self, end: u64) {
        let mut a = self.lock();
        while a.busy && end > a.ready {
            a = self.idle.wait(a).unwrap_or_else(|e| e.into_inner());
        }
        a.ready = a.ready.max(end);
    }
    /// Have more filled, by a thread of its own, once half of the last lot is used.
    fn keep_ahead(space: &Arc<Space>, end: u64) {
        let mut a = space.lock();
        if a.off || a.busy || a.ready - end.min(a.ready) >= a.step / 2 {
            return;
        }
        if a.ready > end {
            a.step = (a.step * 2).min(MOST_STEP);
        }
        let (from, n) = (a.ready, a.step);
        a.busy = true;
        let s = space.clone();
        if std::thread::Builder::new().name("log-space".into()).spawn(move || s.fill(from, n)).is_err() {
            (a.busy, a.off) = (false, true);
        }
    }
    fn fill(&self, from: u64, n: u64) {
        let file = self.file.as_ref().expect("off without a file");
        let zeros = vec![0u8; 1 << 20];
        let filled = reserve(file, from, n)
            .and_then(|_| (0..n / zeros.len() as u64).try_for_each(|i| write_at(file, &zeros, from + i * zeros.len() as u64)))
            .and_then(|_| plain_fsync(file));
        let mut a = self.lock();
        match filled {
            Ok(()) => a.ready = from + n,
            // A full disk, most likely. The log goes on without.
            Err(_) => {
                a.off = true;
                let _ = file.set_len(from);
            }
        }
        a.busy = false;
        self.idle.notify_all();
    }
}

/// Take the disk space first, so a full disk is heard of here and not when the zeros are synced.
#[cfg(target_os = "linux")]
fn reserve(file: &File, from: u64, n: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn posix_fallocate64(fd: i32, at: i64, n: i64) -> i32;
    }
    // SAFETY: the descriptor belongs to `file`, which is open for the whole call.
    match unsafe { posix_fallocate64(file.as_raw_fd(), from as i64, n as i64) } {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}
#[cfg(not(target_os = "linux"))]
fn reserve(_: &File, _: u64, _: u64) -> io::Result<()> {
    Ok(())
}

/// The same file, opened again. None if the name is another file by now.
#[cfg(unix)]
fn open_again(path: &std::path::Path, file: &File) -> Option<File> {
    use std::os::unix::fs::MetadataExt;
    let again = OpenOptions::new().write(true).open(path).ok()?;
    let (a, b) = (again.metadata().ok()?, file.metadata().ok()?);
    (a.dev() == b.dev() && a.ino() == b.ino()).then_some(again)
}
#[cfg(not(unix))]
fn open_again(_: &std::path::Path, _: &File) -> Option<File> {
    None
}

/// Take a log's file for this database alone, until it is closed or this
/// program ends: two writing to one file would each write over the other.
/// Where the file system knows no such thing, as some network ones, go on.
fn only_one(file: &File) -> io::Result<()> {
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(io::ErrorKind::ResourceBusy, "this data file is open already, here or in another server: it can be open only once")),
        _ => Ok(()),
    }
}

/// Make bytes just written safe. On Linux not the time of the change, which
/// `fsync` would write down each time; the file's size is, if it grew.
fn sync_added(file: &File, flush: Flush) -> io::Result<()> {
    match flush {
        Flush::Never | Flush::Later => Ok(()),
        Flush::System if !cfg!(target_os = "linux") => plain_fsync(file),
        _ => file.sync_data(),
    }
}

/// How hard each write is pushed toward the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flush {
    /// Until the drive says the bytes are on it. Survives a power cut.
    Drive,
    /// `fsync`: survives a crash of the program or the operating system. On
    /// a Mac the drive may still hold the last writes in its cache.
    System,
    /// Don't wait. Survives a crash of the program only.
    Never,
    /// Don't even wait for the write: it is made by a thread of its own, some
    /// milliseconds later. When the program ends, in whatever way, what was
    /// answered since is lost; the log ends at a whole transaction all the
    /// same. What PostgreSQL's `synchronous_commit=off` and MySQL's
    /// `innodb_flush_log_at_trx_commit=0` promise.
    Later,
}

impl Flush {
    /// Whether the disk is waited for.
    fn waits(self) -> bool {
        matches!(self, Flush::Drive | Flush::System)
    }
}

pub struct Disk {
    path: std::path::PathBuf,
    file: File,
    flush: Flush,
    /// Where the part of the log in `file` starts.
    start: Start,
    /// A cut was half done: nothing more is written.
    dead: bool,
    /// With group commit: appends are handed to the group, which writes and syncs.
    group: Option<Arc<Group>>,
}

impl Drop for Disk {
    /// What was handed to a group and never waited for still reaches the file,
    /// and the space prepared after it is cut off.
    fn drop(&mut self) {
        if let Some(g) = self.group.clone() {
            let to = g.to();
            to.space.lock().off = true;
            if self.settle().is_ok() {
                let (a, end) = (to.space.still(), g.handed.load(std::sync::atomic::Ordering::SeqCst) - to.shift);
                if a.ready > end && self.flush.waits() && self.file.set_len(end).is_ok() {
                    let _ = plain_fsync(&self.file);
                }
            }
        }
        // A connection may hold the group, and with it the file, a while longer.
        let _ = self.file.unlock();
    }
}

impl Disk {
    pub fn open(path: &std::path::Path, flush: Flush) -> io::Result<Disk> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        only_one(&file)?;
        let start = Start::read(&mut file)?;
        parts::tidy(path, &mut file, start.base)?;
        let _ = std::fs::remove_file(parts::beside(path, ".new"));
        Ok(Disk { path: path.to_owned(), file, flush, start, dead: false, group: None })
    }
    /// The log's first bytes, up to `max`, to tell what kind of log it is. As
    /// many as are at hand: no older part is read for them.
    pub fn head(&mut self, max: usize) -> io::Result<Vec<u8>> {
        if self.start.base == 0 {
            return self.read_part(0, max);
        }
        Ok(self.start.first[..self.start.first.len().min(max)].to_vec())
    }
    /// With a group: everything handed over is in the file.
    fn settle(&self) -> io::Result<()> {
        match &self.group {
            Some(g) => g.wait(g.written()),
            None => Ok(()),
        }
    }
    fn place(&self, file: File, end: u64, shift: u64) -> Arc<Place> {
        Arc::new(Place { space: Space::new(if !self.flush.waits() { None } else { open_again(&self.path, &file) }, end), file, shift })
    }
    /// Where the log ends, once settled: with a group, zeros may follow.
    fn end(&self) -> u64 {
        self.group.as_ref().map_or(u64::MAX, |g| g.handed.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn alive(&self) -> io::Result<()> {
        if self.dead { Err(io::Error::other("the log's file was being changed for another when the disk failed: open the database again")) } else { Ok(()) }
    }

    /// Make a file or a folder safe, as safe as this log is kept.
    fn safe(&self, f: &File) -> io::Result<()> {
        match self.flush {
            Flush::Drive => f.sync_all(),
            Flush::System => plain_fsync(f),
            Flush::Never | Flush::Later => Ok(()),
        }
    }

    /// The new part, made and in place under the log's name. `true` with an
    /// error: it may or may not be in place.
    fn cut_files(&self, start: &Start, tail: &[u8]) -> Result<File, (bool, io::Error)> {
        let (new, folder, old) = (parts::beside(&self.path, ".new"), parts::beside(&self.path, ".parts"), parts::name(&self.path, self.start.base));
        let home = match self.path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => std::path::Path::new("."),
        };
        let mut linked = false;
        let mut made = || -> io::Result<File> {
            parts::step(1)?;
            let mut f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&new)?;
            // Who may read the log may read this one, and no one else.
            f.set_permissions(self.file.metadata()?.permissions())?;
            // Before it has the log's name: no one opens it in between.
            only_one(&f)?;
            f.write_all(&start.header())?;
            f.write_all(tail)?;
            parts::step(2)?;
            self.safe(&f)?;
            parts::step(3)?;
            std::fs::create_dir_all(&folder)?;
            self.safe(&File::open(home)?)?;
            parts::step(4)?;
            std::fs::hard_link(&self.path, &old)?;
            linked = true;
            parts::step(5)?;
            self.safe(&File::open(&folder)?)?;
            parts::step(6)?;
            std::fs::rename(&new, &self.path)?;
            Ok(f)
        };
        match made() {
            Ok(f) => parts::step(7).and_then(|_| self.safe(&File::open(home)?)).map(|_| f).map_err(|e| (true, e)),
            Err(e) => {
                let _ = std::fs::remove_file(&new);
                if linked {
                    let _ = std::fs::remove_file(&old);
                }
                Err((false, e))
            }
        }
    }
}

#[cfg(unix)]
fn plain_fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn fsync(fd: i32) -> i32;
    }
    // SAFETY: the descriptor belongs to `file`, which is open for the whole call.
    if unsafe { fsync(file.as_raw_fd()) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}
#[cfg(not(unix))]
fn plain_fsync(file: &File) -> io::Result<()> {
    file.sync_data()
}

impl Medium for Disk {
    fn tail_at(&self, at: u64, _: &[u8]) -> Option<(Box<dyn crate::follow::Tail>, u64)> {
        Some((Box::new(crate::follow::Files { path: self.path.clone(), at }), at))
    }
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.settle()?;
        self.read_part(0, usize::MAX)
    }
    fn read_part(&mut self, at: u64, max: usize) -> io::Result<Vec<u8>> {
        self.settle()?;
        // The log's own header, without the first part.
        if let Some(b) = (at as usize).checked_add(max).and_then(|to| self.start.first.get(at as usize..to)) {
            return Ok(b.to_vec());
        }
        let (mut at, mut max) = (at, max as u64);
        let mut buf = Vec::new();
        if at < self.start.base {
            let to = at.saturating_add(max).min(self.start.base);
            buf = parts::read_older(&self.path, at, to)?;
            max -= to - at;
            at = to;
            if max == 0 {
                return Ok(buf);
            }
        }
        self.file.seek(SeekFrom::Start(at - self.start.shift))?;
        let max = max.min(self.end().saturating_sub(at));
        (&mut self.file).take(max).read_to_end(&mut buf)?;
        Ok(buf)
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.alive()?;
        if let Some(g) = &self.group {
            return g.hand(bytes);
        }
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(bytes)?;
        sync_added(&self.file, self.flush)
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.settle()?;
        self.alive()?;
        if len < self.start.base {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the log isn't cut back into an older part"));
        }
        let to = self.group.as_ref().map(|g| g.to());
        let space = to.as_ref().map(|t| t.space.still());
        self.file.set_len(len - self.start.shift)?;
        if let Some(mut a) = space {
            a.ready = len - self.start.shift;
        }
        if let Some(g) = &self.group {
            g.written.store(len, std::sync::atomic::Ordering::SeqCst);
            g.handed.store(len, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut st) = g.state.lock() {
                st.0 = st.0.min(len);
            }
        }
        // The new size itself has to be safe: what was cut off must not come back.
        match self.flush {
            Flush::Drive => self.file.sync_all(),
            Flush::System => plain_fsync(&self.file),
            Flush::Never | Flush::Later => Ok(()),
        }
    }
    fn group(&mut self) -> Option<Arc<Group>> {
        if self.group.is_none() {
            let end = self.file.seek(SeekFrom::End(0)).ok()?;
            let to = self.place(self.file.try_clone().ok()?, end, self.start.shift);
            let end = end + self.start.shift;
            self.group = Some(Arc::new(Group {
                to: std::sync::Mutex::new(to),
                flush: self.flush,
                written: std::sync::atomic::AtomicU64::new(end),
                handed: std::sync::atomic::AtomicU64::new(end),
                queue: Default::default(),
                late: Default::default(),
                pending: std::sync::Mutex::new(Vec::new()),
                state: std::sync::Mutex::new((end, false, false)),
                done: std::sync::Condvar::new(),
                at_it: std::sync::atomic::AtomicBool::new(false),
                into: Default::default(),
                bad: Default::default(), left: Default::default(),
                syncs: std::sync::atomic::AtomicU64::new(0),
                count: Default::default(), gather: Default::default(),
            }));
        }
        self.group.clone()
    }
    fn handed(&self) -> Option<Arc<Group>> {
        self.group.clone()
    }
    fn sync_now(&mut self) -> io::Result<()> {
        match &self.group {
            Some(g) => g.wait(g.written()),
            None => Ok(()),
        }
    }
    fn part(&self) -> u64 {
        match &self.group {
            Some(g) => g.written() - self.start.base,
            None => self.file.metadata().map_or(0, |m| m.len() + self.start.shift - self.start.base),
        }
    }
    fn cut(&mut self, from: u64, first: usize) -> io::Result<bool> {
        self.alive()?;
        let g = self.group.clone();
        // No one may be writing, and nothing may be left to write. It isn't
        // waited for: whoever writes may be waiting for the log, held here.
        let still = match &g {
            Some(g) => {
                let st = g.state.lock().map_err(|_| io::Error::other("a sync failed"))?;
                let nothing = !st.1 && !st.2 && st.0 == g.written() && st.0 == g.handed.load(std::sync::atomic::Ordering::SeqCst);
                if !nothing {
                    return Ok(false);
                }
                Some(st)
            }
            None => None,
        };
        let end = match &still {
            Some(st) => st.0,
            None => self.file.seek(SeekFrom::End(0))? + self.start.shift,
        };
        if from <= self.start.base {
            return Ok(false);
        }
        // Not through `read_part`, which settles.
        let mut read = |at: u64, n: u64| -> io::Result<Vec<u8>> {
            let mut b = Vec::new();
            self.file.seek(SeekFrom::Start(at - self.start.shift))?;
            (&mut self.file).take(n).read_to_end(&mut b)?;
            if b.len() as u64 == n { Ok(b) } else { Err(io::Error::other("the log's file is shorter than what was written to it")) }
        };
        let tail = read(from, end - from)?;
        let head = if self.start.base == 0 { read(0, first as u64)? } else { self.start.first.clone() };
        let Some(start) = Start::at(from, head) else { return Ok(false) };
        let file = match self.cut_files(&start, &tail) {
            Ok(f) => f,
            Err((unsure, e)) => {
                if unsure {
                    // Which file is the log's after a crash can't be said, so neither takes more.
                    self.dead = true;
                    drop(still);
                    if let Some(g) = &g {
                        g.fail();
                    }
                }
                return Err(e);
            }
        };
        let again = file.try_clone();
        self.start = start;
        let old = std::mem::replace(&mut self.file, file);
        if let Some(g) = &g {
            let Ok(again) = again else {
                self.dead = true;
                drop(still);
                g.fail();
                return Err(io::Error::other("the log's new file can't be opened twice"));
            };
            let to = self.place(again, end - self.start.shift, self.start.shift);
            let was = std::mem::replace(&mut *g.to.lock().unwrap_or_else(|e| e.into_inner()), to);
            was.space.lock().off = true;
            // The space after the old part goes, with no one waiting for that.
            let last = end - was.shift;
            let _ = std::thread::Builder::new().name("log-part".into()).spawn(move || {
                if was.space.still().ready > last && old.set_len(last).is_ok() {
                    let _ = plain_fsync(&old);
                }
            });
        }
        drop(still);
        Ok(true)
    }
}

/// Bytes in memory, for tests: can be told to fail after so many bytes.
#[derive(Clone, Default, Debug)]
pub struct Mem {
    pub bytes: Vec<u8>,
    /// Fail the next append after writing this many of its bytes.
    pub fail_append_after: Option<usize>,
    pub fail_truncate: bool,
}

impl Medium for Mem {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        Ok(self.bytes.clone())
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(n) = self.fail_append_after.take() {
            self.bytes.extend(&bytes[..n.min(bytes.len())]);
            return Err(io::Error::other("disk failed on purpose"));
        }
        self.bytes.extend(bytes);
        Ok(())
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        if self.fail_truncate {
            return Err(io::Error::other("truncate failed on purpose"));
        }
        self.bytes.truncate(len as usize);
        Ok(())
    }
}

impl<M: Medium + ?Sized> Medium for Box<M> {
    fn tail_at(&self, at: u64, hint: &[u8]) -> Option<(Box<dyn crate::follow::Tail>, u64)> {
        (**self).tail_at(at, hint)
    }
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        (**self).read_all()
    }
    fn read_part(&mut self, at: u64, max: usize) -> io::Result<Vec<u8>> {
        (**self).read_part(at, max)
    }
    fn read_tail(&mut self, at: u64, hint: &[u8]) -> io::Result<Vec<u8>> {
        (**self).read_tail(at, hint)
    }
    fn mark(&self) -> Vec<u8> {
        (**self).mark()
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        (**self).append(bytes)
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        (**self).truncate(len)
    }
    fn group(&mut self) -> Option<Arc<Group>> {
        (**self).group()
    }
    fn handed(&self) -> Option<Arc<Group>> {
        (**self).handed()
    }
    fn sync_now(&mut self) -> io::Result<()> {
        (**self).sync_now()
    }
    fn part(&self) -> u64 {
        (**self).part()
    }
    fn cut(&mut self, from: u64, first: usize) -> io::Result<bool> {
        (**self).cut(from, first)
    }
    fn room(&self, n: usize) -> usize {
        (**self).room(n)
    }
    fn expect(&mut self, appends: usize) -> io::Result<()> {
        (**self).expect(appends)
    }
}

#[derive(Debug)]
pub enum LogError {
    Io(io::Error),
    NotALog,
    /// Damage before the end of the file, at this byte.
    Corrupt { offset: u64 },
    /// An earlier write failed and couldn't be taken back. Reopen.
    Poisoned,
    TooLarge(usize),
    /// The log ends before the point a checkpoint was taken at: its end was lost.
    EndsBeforeCheckpoint { log_len: u64, checkpoint_at: u64 },
    /// The checkpoint's hash isn't where it says in the log: they come from
    /// different histories.
    NotThisLog { at: u64 },
}

impl From<io::Error> for LogError {
    fn from(e: io::Error) -> Self {
        LogError::Io(e)
    }
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogError::Io(e) => write!(f, "disk error: {e}"),
            LogError::NotALog => write!(f, "the file isn't a BeengaDB log"),
            LogError::Corrupt { offset } => write!(f, "the log is damaged at byte {offset}"),
            LogError::Poisoned => write!(f, "an earlier write failed and couldn't be taken back: reopen the database"),
            LogError::TooLarge(n) => write!(f, "one transaction of {n} bytes is larger than the log allows"),
            LogError::EndsBeforeCheckpoint { log_len, checkpoint_at } => {
                write!(f, "the log ends at byte {log_len}, before the checkpoint taken at byte {checkpoint_at}: the end of the log was lost")
            }
            LogError::NotThisLog { at } => write!(f, "the checkpoint's hash isn't at byte {at} of the log: they come from different histories"),
        }
    }
}

pub(crate) fn frame_hash(prev: &Hash, body: &[u8]) -> Hash {
    let mut both = Vec::with_capacity(32 + body.len());
    both.extend(prev);
    both.extend(body);
    sha256(&both)
}

pub fn frame(prev: &Hash, body: &[u8]) -> Vec<u8> {
    frame_with(&frame_hash(prev, body), body)
}

/// A frame whose hash is already worked out.
fn frame_with(hash: &Hash, body: &[u8]) -> Vec<u8> {
    let n = body.len() as u32;
    let mut out = Vec::with_capacity(body.len() + FRAME_OVERHEAD);
    out.extend(n.to_le_bytes());
    out.extend((n ^ LEN_SCRAMBLE).to_le_bytes());
    out.extend(body);
    out.extend(hash);
    out
}

/// The body's length at the start of a frame, and whether it was written with
/// the one before it. None if the two copies differ or it is too long.
pub(crate) fn lengths(b: &[u8]) -> Option<(usize, bool)> {
    let a = u32::from_le_bytes(b[..4].try_into().expect("four"));
    let twice = u32::from_le_bytes(b[4..8].try_into().expect("four"));
    let n = a & !JOINED;
    (a ^ LEN_SCRAMBLE == twice && n <= MAX_FRAME).then_some((n as usize, a != n))
}

/// Whether some sector of what lies from `at` to `end` was never written: it
/// is zeros from `at` on. `start` is where `bytes` begin in the file.
pub(crate) fn sector_missing(bytes: &[u8], at: usize, end: usize, start: u64) -> bool {
    let (mut from, end) = (at, end.min(bytes.len()));
    while from < end {
        let to = (((start + from as u64) / SECTOR + 1) * SECTOR - start).min(bytes.len() as u64) as usize;
        if bytes[from..to].iter().all(|x| *x == 0) {
            return true;
        }
        from = to;
    }
    false
}

/// Whether a whole frame comes after byte `at` that was written once all
/// before it was synced. A frame's hash is over the 32 bytes before it and its
/// body, so one can be checked wherever it is.
fn synced_after(bytes: &[u8], at: usize) -> bool {
    let last = bytes.iter().rposition(|x| *x != 0).unwrap_or(0);
    (at + 1..last).any(|q| {
        let rest = &bytes[q..];
        if q < 32 || rest.len() < FRAME_OVERHEAD {
            return false;
        }
        let Some((n, false)) = lengths(rest) else { return false };
        let Some(hash) = rest.get(8 + n..FRAME_OVERHEAD + n) else { return false };
        frame_hash(bytes[q - 32..q].try_into().expect("a hash"), &rest[8..8 + n])[..] == *hash
    })
}

pub(crate) fn header() -> Vec<u8> {
    let mut h = MAGIC.to_vec();
    h.extend([0u8; HEADER_LEN - 8]);
    h
}

/// The head after each transaction of a log, from the bodies `Log::open`
/// returned: `heads(b)[n]` is the head after n transactions, `heads(b)[0]`
/// that of an empty log.
pub fn heads(bodies: &[Vec<u8>]) -> Vec<Hash> {
    let mut out = vec![sha256(&header())];
    for b in bodies {
        let next = frame_hash(out.last().expect("one at least"), b);
        out.push(next);
    }
    out
}

/// What opening found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub transactions: u64,
    /// Bytes of an unfinished last write that were cut off.
    pub dropped_tail_bytes: u64,
}

/// A point in the log: how many transactions came before it, its byte
/// offset, the hash that ends there, and the medium's own hint for finding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub entries: u64,
    pub len: u64,
    pub head: Hash,
    pub hint: Vec<u8>,
}

pub struct Log<M: Medium> {
    medium: M,
    head: Hash,
    len: u64,
    entries: u64,
    poisoned: bool,
}

impl<M: Medium> Log<M> {
    /// Open a log, cutting off an unfinished last write. Returns the body of
    /// every whole frame, in order.
    pub fn open(mut medium: M) -> Result<(Log<M>, Vec<Vec<u8>>, Recovery), LogError> {
        let bytes = medium.read_all()?;
        let h = header();
        if bytes.len() < HEADER_LEN {
            // Empty, or a crash while the header was written.
            if !h.starts_with(&bytes) {
                return Err(LogError::NotALog);
            }
            medium.truncate(0)?;
            medium.append(&h)?;
            let head = sha256(&h);
            let dropped = bytes.len() as u64;
            return Ok((Log { medium, head, len: HEADER_LEN as u64, entries: 0, poisoned: false }, Vec::new(), Recovery { transactions: 0, dropped_tail_bytes: dropped }));
        }
        if bytes[..HEADER_LEN] != h[..] {
            return Err(LogError::NotALog);
        }
        Log::walk(medium, &bytes[HEADER_LEN..], HEADER_LEN as u64, sha256(&bytes[..HEADER_LEN]), 0)
    }

    /// Open a log from the point `mark` gave, reading nothing before it but
    /// the 32-byte hash that ends there. Returns the bodies after the mark;
    /// the transactions in `Recovery` count those before it too.
    pub fn open_at(mut medium: M, mark: &Mark) -> Result<(Log<M>, Vec<Vec<u8>>, Recovery), LogError> {
        if mark.entries == 0 || mark.len < (HEADER_LEN + FRAME_OVERHEAD) as u64 {
            let (log, bodies, rec) = Log::open(medium)?;
            if log.entries == 0 && mark.entries > 0 {
                return Err(LogError::EndsBeforeCheckpoint { log_len: log.len, checkpoint_at: mark.len });
            }
            return Ok((log, bodies, rec));
        }
        let bytes = medium.read_tail(mark.len - 32, &mark.hint)?;
        if bytes.len() < 32 {
            return Err(LogError::EndsBeforeCheckpoint { log_len: mark.len - 32 + bytes.len() as u64, checkpoint_at: mark.len });
        }
        if bytes[..32] != mark.head[..] {
            return Err(LogError::NotThisLog { at: mark.len });
        }
        Log::walk(medium, &bytes[32..], mark.len, mark.head, mark.entries)
    }

    /// Read frames from `bytes`, which start at byte `start` of the log,
    /// after `before` transactions whose last hash is `prev`.
    fn walk(mut medium: M, bytes: &[u8], start: u64, mut prev: Hash, before: u64) -> Result<(Log<M>, Vec<Vec<u8>>, Recovery), LogError> {
        let mut at = 0usize;
        let mut bodies = Vec::new();
        let mut unfinished = false;
        while at < bytes.len() {
            let rest = &bytes[at..];
            if rest.len() < 8 {
                unfinished = true;
                break;
            }
            let Some((n, _)) = lengths(rest) else {
                // A tail of nothing but zeros is space prepared, or an unfinished write.
                if rest.iter().all(|x| *x == 0) || (sector_missing(bytes, at, at + 8, start) && !synced_after(bytes, at)) {
                    unfinished = true;
                    break;
                }
                return Err(LogError::Corrupt { offset: start + at as u64 });
            };
            let end = 8 + n + 32;
            if end > rest.len() {
                unfinished = true;
                break;
            }
            let body = &rest[8..end - 32];
            let hash = frame_hash(&prev, body);
            if hash[..] != rest[end - 32..end] {
                // A last frame that fails its check, with nothing but zeros
                // after it, is an unfinished write. Anything else is damage.
                if rest[end..].iter().all(|x| *x == 0) || (sector_missing(bytes, at, at + end, start) && !synced_after(bytes, at)) {
                    unfinished = true;
                    break;
                }
                return Err(LogError::Corrupt { offset: start + at as u64 });
            }
            bodies.push(body.to_vec());
            prev = hash;
            at += end;
        }
        // Zeros a sector long or more were space, not something written.
        let zeros = bytes[at..].iter().rev().take_while(|x| **x == 0).count();
        let dropped = (bytes.len() - at - if zeros as u64 >= SECTOR { zeros } else { 0 }) as u64;
        let len = start + at as u64;
        if unfinished && bytes.len() > at {
            medium.truncate(len)?;
        }
        let n = bodies.len() as u64;
        Ok((Log { medium, head: prev, len, entries: before + n, poisoned: false }, bodies, Recovery { transactions: before + n, dropped_tail_bytes: dropped }))
    }

    /// Where the log stands now, for a checkpoint to name.
    pub fn mark(&self) -> Mark {
        Mark { entries: self.entries, len: self.len, head: self.head, hint: self.medium.mark() }
    }

    /// Write one transaction and make it safe. On failure the partial frame
    /// is taken back off; if that fails too, the log refuses further writes.
    pub fn append(&mut self, body: &[u8]) -> Result<(), LogError> {
        self.append_as(body, false)
    }

    fn append_as(&mut self, body: &[u8], late: bool) -> Result<(), LogError> {
        if self.poisoned {
            return Err(LogError::Poisoned);
        }
        if body.len() > MAX_FRAME as usize {
            return Err(LogError::TooLarge(body.len()));
        }
        // The hash is worked out once: it goes in the frame and becomes the head.
        let head = frame_hash(&self.head, body);
        let f = frame_with(&head, body);
        if let Err(e) = self.medium.append(&f) {
            // One made late is made by whoever is writing for the group. Cutting
            // the file back would wait for that writer, itself.
            if late || self.medium.truncate(self.len).is_err() {
                self.poisoned = true;
            }
            return Err(LogError::Io(e));
        }
        self.head = head;
        self.len += f.len() as u64;
        self.entries += 1;
        Ok(())
    }

    /// Hand syncing to a group (group commit).
    pub fn group(&mut self) -> Option<Arc<Group>> {
        self.medium.group()
    }

    /// With group commit, who to wait on for what is written so far to be
    /// safe, and how far that is. Without it, it is.
    pub fn unsynced(&self) -> Option<(Arc<Group>, u64)> {
        let g = self.medium.handed()?;
        let upto = g.written();
        Some((g, upto))
    }

    /// Go on in a new file from here. Everything written must be synced. Whether it did.
    pub fn cut(&mut self) -> Result<bool, LogError> {
        if self.poisoned || self.entries == 0 {
            return Ok(false);
        }
        // Opening at a mark reads the hash that ends there.
        self.medium.cut(self.len - 32, HEADER_LEN).map_err(LogError::Io)
    }

    /// Make everything written so far safe now.
    pub fn sync_now(&mut self) -> Result<(), LogError> {
        self.medium.sync_now().map_err(LogError::Io)
    }

    pub fn head(&self) -> (u64, Hash) {
        (self.entries, self.head)
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }
    pub fn into_medium(self) -> M {
        self.medium
    }
}

#[cfg(all(test, unix))]
mod group_tests {
    use super::*;
    use std::os::fd::FromRawFd;

    /// Syncs wait for those about to commit only while that makes more commits.
    /// Clients are played here: each is back so long after its answer.
    #[test]
    fn a_sync_waits_only_where_that_pays() {
        use std::time::{Duration, Instant};
        let us = Duration::from_micros;
        // How many clients, how long each takes to be back, how long a sync takes; whether waiting pays.
        for (clients, back, sync, pays) in [(8, 60, 600, true), (64, 100, 600, true), (8, 590, 600, false), (8, 3000, 600, false), (1, 60, 600, false), (2, 50, 600, true)] {
            let (mut g, start) = (Gather::default(), Instant::now());
            // When each commits next.
            let mut next: Vec<Duration> = (0..clients).map(|i| us(i * 7)).collect();
            let (mut now, mut covered, mut on, mut syncs) = (us(0), 0u64, 0, 0);
            let mut done = 0u64;
            for turn in 0..5 * KEPT {
                now = now.max(*next.iter().min().unwrap());
                let mut there = next.iter().filter(|t| **t <= now).count() as u64;
                if let Some((all, until)) = g.wants() {
                    let until = until.saturating_duration_since(start);
                    while covered + there < all && now < until {
                        now = next.iter().filter(|t| **t > now).min().copied().unwrap_or(until).min(until);
                        there = next.iter().filter(|t| **t <= now).count() as u64;
                    }
                    assert!(now <= until.max(now), "past its time");
                }
                let (began, mine) = (now, now);
                now += us(sync);
                next.iter_mut().filter(|t| **t <= mine).enumerate().for_each(|(i, t)| *t = now + us(back + i as u64 * 7 % 50));
                covered += there;
                done += there;
                g.made(start + began, start + now, covered, covered + next.iter().filter(|t| **t <= now).count() as u64);
                if turn > KEPT {
                    (on, syncs) = (on + g.on as u32, syncs + 1);
                }
            }
            assert_eq!(on * 2 > syncs, pays, "{clients} clients back after {back} us: waited at {on} of {syncs}, {done} commits");
            // Someone comes after a long pause: no one else is waited for.
            let late = start + now + Duration::from_secs(1);
            g.made(late, late + us(sync), covered + 1, covered + 1);
            assert!(g.wants().is_none(), "alone, and it waits");
        }
    }

    /// Everyone stops for a while in the middle of timing one way: that says
    /// nothing about it, and the timing begins again. Both ways are as good here.
    #[test]
    fn a_pause_is_not_taken_for_a_slow_disk() {
        use std::time::{Duration, Instant};
        for pause_at in 1..2 * TIMED {
            let (mut g, mut now, mut covered) = (Gather::default(), Instant::now(), 0);
            for i in 0..4 * TIMED {
                if i == pause_at {
                    now += Duration::from_millis(50);
                }
                let began = now;
                now += Duration::from_micros(600);
                covered += 4;
                g.made(began, now, covered, covered + 4);
            }
            assert!(g.kept && !g.on, "a pause before sync {pause_at}: it waits, and nothing was gained by that");
        }
    }

    /// Left to be written later, it is in the file soon with no one waiting;
    /// once a write fails, the next has to wait and hears of it.
    #[test]
    fn what_is_left_is_written_and_a_failure_is_heard() {
        let dir = std::env::temp_dir().join(format!("beenga-later-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let soon = |what: &str, f: &dyn Fn() -> bool| {
            let from = std::time::Instant::now();
            while !f() {
                assert!(from.elapsed().as_secs() < 20, "{what}");
                std::thread::yield_now();
            }
        };
        for flush in [Flush::Later, Flush::Never, Flush::System] {
            let path = dir.join(format!("{flush:?}"));
            let mut d = Disk::open(&path, flush).unwrap();
            let g = d.group().unwrap();
            for i in 1..=50u8 {
                d.append(&[i; 7]).unwrap();
                assert_eq!(g.leave(g.written()), flush == Flush::Later, "only then is it left");
            }
            if flush != Flush::Later {
                continue;
            }
            soon("what was left is never written", &|| g.synced() == g.written());
            assert_eq!(std::fs::read(&path).unwrap()[g.written() as usize - 7..][..7], [50; 7]);
            // While nothing can be written, no more than `LEFT` is left; then it goes on.
            let held = g.state.lock().unwrap();
            let some = vec![9u8; 1 << 20];
            let from = g.written();
            while g.leave(g.written()) {
                assert!(g.written() - from <= LEFT, "{} bytes answered and not written", g.written() - from);
                d.append(&some).unwrap();
            }
            assert!(g.written() - from >= LEFT, "only {} bytes were left", g.written() - from);
            drop(held);
            g.wait(g.written()).unwrap();
            assert!(g.leave(g.written()), "it is written, and still not left");
            // A file that takes no writes from here on.
            let place = g.to();
            *g.to.lock().unwrap() = Arc::new(Place { file: File::open(&path).unwrap(), space: Arc::clone(&place.space), shift: place.shift });
            d.append(&[51; 7]).unwrap();
            assert!(g.leave(g.written()), "no one knows yet");
            soon("a write that failed isn't noticed", &|| !g.leave(g.written()));
            assert!(g.wait(g.written()).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The space prepared after the log goes on in the file a cut makes, and is
    /// counted in that file's own bytes.
    #[test]
    fn space_is_prepared_in_the_new_part() {
        let dir = std::env::temp_dir().join(format!("beenga-space-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = Disk::open(&dir.join("data"), Flush::System).unwrap();
        d.append(&vec![7; 3 << 20]).unwrap();
        let g = d.group().unwrap();
        assert!(d.cut((3 << 20) - 32, 16).unwrap());
        let at_end = |d: &Disk| assert_eq!(g.to().space.still().ready, d.file.metadata().unwrap().len(), "what is ready is what the file has");
        at_end(&d);
        for _ in 0..3 {
            d.append(&[8; 1000]).unwrap();
            g.wait(g.written()).unwrap();
            at_end(&d);
        }
        assert!(d.file.metadata().unwrap().len() >= FIRST_STEP, "none was prepared");
        assert_eq!(d.read_part((3 << 20) - 1, usize::MAX).unwrap(), [&[7][..], &[8; 3000]].concat());
        drop(d);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// No space can be had (a full disk, or a file that has another name by
    /// now): the log goes on without, and holds what it was given.
    #[test]
    fn a_log_without_space_goes_on() {
        let dir = std::env::temp_dir().join(format!("beenga-no-space-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for moved in [false, true] {
            let path = dir.join(format!("log-{moved}"));
            let mut d = Disk::open(&path, Flush::System).unwrap();
            let now = if moved { dir.join("elsewhere") } else { path.clone() };
            if moved {
                std::fs::rename(&path, &now).unwrap();
                std::fs::write(&path, b"another file").unwrap();
            }
            let g = d.group().unwrap();
            assert_eq!(g.to().space.file.is_none(), moved);
            if !moved {
                // A file that can't be written: every fill fails.
                let read_only = File::open(&path).unwrap();
                let end = g.written();
                d.group = Some(Arc::new(Group { to: std::sync::Mutex::new(Arc::new(Place { file: d.file.try_clone().unwrap(), space: Space::new(Some(read_only), end), shift: 0 })), flush: Flush::System, written: end.into(), handed: end.into(), queue: Default::default(), late: Default::default(), pending: Default::default(), state: Default::default(), done: Default::default(), at_it: Default::default(), into: Default::default(), bad: Default::default(), left: Default::default(), syncs: Default::default(), count: Default::default(), gather: Default::default() }));
            }
            let g = d.group().unwrap();
            let mut want = Vec::new();
            for i in 0..50u8 {
                d.append(&[i + 1; 1000]).unwrap();
                want.extend([i + 1; 1000]);
                g.wait(g.written()).unwrap();
            }
            assert!(g.to().space.still().off, "moved {moved}: still trying");
            assert!(std::fs::read(&now).unwrap() == want);
            drop(d);
            assert!(std::fs::read(&now).unwrap() == want);
            assert!(!moved || std::fs::read(&path).unwrap() == b"another file");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// After a sync fails, no wait succeeds again, not even for bytes synced
    /// before: what was written since may not be on disk (found missing by a
    /// deliberate break). Each wait runs on a thread, so a wait that never
    /// returns fails the test instead of hanging it.
    #[test]
    fn a_failed_sync_fails_every_wait_after_it() {
        // SAFETY: no descriptor this high can be open, so the File owns
        // nothing and every sync of it fails. It is never closed (forgotten
        // below), so nothing else's descriptor is touched.
        let file = unsafe { File::from_raw_fd(1_000_000) };
        let g = Arc::new(Group {
            to: std::sync::Mutex::new(Arc::new(Place { file, space: Space::new(None, 0), shift: 0 })),
            flush: Flush::System,
            written: std::sync::atomic::AtomicU64::new(10),
            handed: std::sync::atomic::AtomicU64::new(0),
            queue: Default::default(),
            late: Default::default(),
            pending: std::sync::Mutex::new(Vec::new()),
            state: std::sync::Mutex::new((0, false, false)),
            done: std::sync::Condvar::new(),
            at_it: std::sync::atomic::AtomicBool::new(false),
            into: Default::default(),
            bad: Default::default(), left: Default::default(),
            syncs: std::sync::atomic::AtomicU64::new(0),
                count: Default::default(), gather: Default::default(),
        });
        let mut threads = Vec::new();
        let mut wait = |upto: u64| {
            let (tx, rx) = std::sync::mpsc::channel();
            let g2 = Arc::clone(&g);
            threads.push(std::thread::spawn(move || {
                let _ = tx.send(g2.wait(upto).is_err());
            }));
            rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the wait never returned")
        };
        assert!(wait(10), "a failed sync was reported as done");
        assert!(wait(10), "a second wait after a failure succeeded");
        assert!(wait(0), "a wait for nothing succeeded after a failure");
        for t in threads {
            t.join().unwrap();
        }
        let g = Arc::try_unwrap(g).ok().expect("every thread has ended");
        let to = Arc::try_unwrap(g.to.into_inner().unwrap()).ok().expect("no one writes");
        std::mem::forget(to.file);
    }
}

type AnyLog = Log<Box<dyn Medium + Send>>;

/// A database's log, shared with whoever writes for its group.
struct Shared {
    log: std::sync::Mutex<AnyLog>,
    group: std::sync::OnceLock<Arc<Group>>,
}

impl Shared {
    /// The log with everything queued in it. The queue is taken with the log
    /// held, so two who settle at once can't cross.
    fn settled(&self) -> io::Result<std::sync::MutexGuard<'_, AnyLog>> {
        let mut log = self.log.lock().map_err(|_| io::Error::other("a write of the log failed"))?;
        if let Some(g) = self.group.get() {
            let bodies = std::mem::take(&mut *g.queue.lock().map_err(|_| io::Error::other("a write of the log failed"))?);
            if let Err(e) = log.medium.expect(bodies.len()) {
                g.fail();
                return Err(e);
            }
            for b in &bodies {
                if let Err(e) = log.append_as(b, true) {
                    // Those after it are gone too: their commits must hear it.
                    g.fail();
                    return Err(io::Error::other(e.to_string()));
                }
            }
            debug_assert!(bodies.is_empty() || g.handed.load(std::sync::atomic::Ordering::SeqCst) <= g.written());
        }
        Ok(log)
    }
}

impl Late for Shared {
    fn settle(&self) -> io::Result<()> {
        self.settled().map(drop)
    }
}

/// The log as the database holds it. With group commit a transaction is only
/// queued by `commit`: whoever writes next hashes, seals and writes it, with
/// no lock of the database. Everything else here settles the queue first.
///
/// While the guard `log` gives is held, nothing may wait on the group: the
/// one writing may be waiting for the log.
pub struct DbLog {
    shared: Arc<Shared>,
    /// What an entry takes in the file beside its body, once there is a group.
    extra: usize,
}

impl DbLog {
    pub fn new(log: AnyLog) -> DbLog {
        DbLog { shared: Arc::new(Shared { log: std::sync::Mutex::new(log), group: Default::default() }), extra: 0 }
    }
    pub fn log(&self) -> io::Result<std::sync::MutexGuard<'_, AnyLog>> {
        self.shared.settled()
    }
    pub fn group(&mut self) -> Option<Arc<Group>> {
        if let Some(g) = self.shared.group.get() {
            return Some(g.clone());
        }
        let mut log = self.shared.log.lock().ok()?;
        let g = log.medium.group()?;
        self.extra = log.medium.room(FRAME_OVERHEAD);
        drop(log);
        let late: std::sync::Weak<Shared> = Arc::downgrade(&self.shared);
        let _ = g.late.set(late);
        let _ = self.shared.group.set(g.clone());
        Some(g)
    }
    pub fn commit(&self, body: Vec<u8>) -> Result<(), LogError> {
        if body.len() > MAX_FRAME as usize {
            return Err(LogError::TooLarge(body.len()));
        }
        match self.shared.group.get() {
            Some(g) => {
                let size = (body.len() + self.extra) as u64;
                g.queue(body, size).map_err(LogError::Io)
            }
            None => self.shared.log.lock().map_err(|_| LogError::Poisoned)?.append(&body),
        }
    }
    /// Cut the log here if its newest part holds `least` bytes or more; 0 for
    /// never. No one may commit meanwhile.
    /// How long its newest part is.
    pub fn part(&self) -> u64 {
        self.log().map_or(0, |l| l.medium.part())
    }
    pub fn cut(&self, least: u64) -> Result<bool, LogError> {
        if least == 0 {
            return Ok(false);
        }
        let log = self.log()?;
        // Most checkpoints cut nothing, and must not wait for the disk.
        if log.medium.part() < least {
            return Ok(false);
        }
        let upto = log.unsynced();
        // Waited for with the log let go: who writes needs it.
        drop(log);
        if let Some((g, upto)) = upto {
            g.wait(upto)?;
        }
        self.log()?.cut()
    }
    /// Its transactions from the first, for a follower. Only with group
    /// commit, which knows what is safe.
    /// `after`: from there on, not from the first.
    pub fn feed(&self, after: Option<&Mark>) -> Option<crate::follow::Feed> {
        self.shared.group.get()?;
        let log = self.log().ok()?;
        Some(match after.filter(|m| m.entries > 0) {
            Some(m) => {
                let (tail, from) = log.medium.tail_at(m.len - 32, &m.hint)?;
                crate::follow::Feed::after(tail, m, m.len - from)
            }
            None => crate::follow::Feed::new(log.medium.tail()?),
        })
    }
    pub fn into_medium(self) -> Option<Box<dyn Medium + Send>> {
        self.shared.settle().ok()?;
        let mut shared = self.shared.clone();
        drop(self);
        // Someone writing for the group holds it for a moment.
        loop {
            match Arc::try_unwrap(shared) {
                Ok(s) => return s.log.into_inner().ok().map(|l| l.into_medium()),
                Err(s) => shared = s,
            }
            std::thread::yield_now();
        }
    }
}

impl Drop for DbLog {
    /// What was queued and never waited for still reaches the file: it is
    /// handed over here, and written as the file is closed.
    fn drop(&mut self) {
        let _ = self.shared.settle();
    }
}
