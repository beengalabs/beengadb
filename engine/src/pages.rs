//! Pages on disk: what a checkpoint saves, so a restart reads the
//! state from here and replays only the log after it.
//!
//! One file, kept across checkpoints:
//!
//!   page 0: header A | page 1: header B | blocks, in any order
//!
//! A page is 16 KiB. A block is one or more whole pages. There are three kinds:
//! - blocks of entries of one run (one sorted map: the rows, one table's ids,
//!   one index...), about a page of them, or one entry that needs more;
//! - lists: for about 300 blocks of a run that follow one another, the first
//!   key of each and where it is;
//! - the tail: the database's catalog, the free pages, and for every run where
//!   its lists are and the first key of each.
//!
//! Each header copy has a counter and says where the tail is. Opening uses the
//! valid copy with the higher counter and reads the tail, and nothing else of
//! a large file: a lookup finds the list by the tail, the block by the list,
//! and reads what it needs through a cache.
//!
//! A checkpoint writes the blocks that changed, the lists that name them and a
//! new tail, makes them safe on disk, and only then writes the other header
//! copy: a crash at any point leaves the previous checkpoint whole. It writes
//! into free pages first: those that neither the checkpoint in use nor the
//! header copy it is about to replace needs. What it replaces becomes free for
//! the next one. So the file grows with what it holds and is never rewritten
//! for its dead pages, unless it is small.
//!
//! Each block is checked: in a plain file by a SHA-256 of the file's id, the
//! block's page number, the checkpoint that wrote it and its bytes; in a sealed file it is encrypted with
//! AES-256-GCM under a data key made for that file, with the same as associated
//! data. Whoever names a block names its checkpoint too, so a block moved,
//! swapped or left from before its pages were used again fails its check.
//! The data key is wrapped for the owner's keys the way the sealed log's is.
//!
//! A small file is checked whole when it is opened, a large one block by block
//! as it is read. A block that fails then stops the statement and leaves a
//! mark beside the file (".suspect"): the next opening checks everything.
//!
//! The file only ever saves time. The log stays whole, so a page file that
//! is missing or damaged is set aside and the log is replayed from the start.

use crate::catalog::{Reader, Writer};
use crate::sha256::sha256;
use crate::store::{Base, Layered};
use crate::types::{Entry, OrdVal, Value};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::ops::Bound;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

pub const PAGE: usize = 16384;
const MAGIC: &[u8; 8] = b"BEENGApg";
/// 2: two header copies, blocks anywhere past them, a count per block.
/// 3: lists of blocks in blocks of their own, free pages, a checkpoint per block.
const VERSION: u32 = 3;
/// Pages 0 and 1 are the header copies.
const FIRST_BLOCK: u64 = 2;
/// Pages a checkpoint writes between one sync and the next.
const SYNC_EVERY: u64 = 2048;
/// A file whose live pages are fewer is written afresh once most of it is free.
pub const SMALL: u64 = 4096;
/// Plain bytes a block aims for: what fits one page with its framing.
const BLOCK_TARGET: usize = PAGE - 4 - 32;

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

// ---- Entries as bytes ----------------------------------------------------------

pub trait Codec: Sized {
    /// How many places after `first` this key would lie, if none between them
    /// were missing. Only a guess, to look there first.
    fn after(&self, first: &Self) -> Option<usize> {
        let _ = first;
        None
    }
    fn put(&self, w: &mut Writer);
    fn take(r: &mut Reader) -> Option<Self>;
    /// Bytes this value holds on the heap once read, beyond its own size,
    /// with 16 for each allocation: what the cache counts it as.
    fn heap(&self) -> usize {
        0
    }
    /// It will be read soon: have what it holds on the heap fetched. First
    /// asked with `deep` false; then, once that is there, with `deep` true for
    /// what lies behind it.
    fn fetch(&self, deep: bool) {
        let _ = deep;
    }
}

/// What an allocation of `n` bytes costs, the allocator's share included.
fn alloc(n: usize) -> usize {
    if n == 0 { 0 } else { n + 16 }
}

impl Codec for u64 {
    fn after(&self, first: &Self) -> Option<usize> {
        self.checked_sub(*first).map(|n| n as usize)
    }
    fn put(&self, w: &mut Writer) {
        w.u64(*self)
    }
    fn take(r: &mut Reader) -> Option<Self> {
        r.u64()
    }
}
impl Codec for u32 {
    fn after(&self, first: &Self) -> Option<usize> {
        self.checked_sub(*first).map(|n| n as usize)
    }
    fn put(&self, w: &mut Writer) {
        w.u32(*self)
    }
    fn take(r: &mut Reader) -> Option<Self> {
        r.u32()
    }
}
impl Codec for i128 {
    fn put(&self, w: &mut Writer) {
        w.0.extend(self.to_le_bytes())
    }
    fn take(r: &mut Reader) -> Option<Self> {
        let lo = r.u64()? as u128;
        let hi = r.u64()? as u128;
        Some((lo | hi << 64) as i128)
    }
}
impl Codec for () {
    fn put(&self, _: &mut Writer) {}
    fn take(_: &mut Reader) -> Option<Self> {
        Some(())
    }
}
impl Codec for String {
    fn put(&self, w: &mut Writer) {
        w.str(self)
    }
    fn take(r: &mut Reader) -> Option<Self> {
        r.str()
    }
    fn heap(&self) -> usize {
        alloc(self.capacity())
    }
}
impl Codec for Value {
    fn fetch(&self, _: bool) {
        if let Value::Text(s) | Value::Json(s) = self {
            (0..s.len().min(256)).step_by(64).for_each(|n| crate::alloc::fetch(s.as_ptr().wrapping_add(n)));
        }
    }
    fn put(&self, w: &mut Writer) {
        w.value(self)
    }
    fn take(r: &mut Reader) -> Option<Self> {
        r.value()
    }
    fn heap(&self) -> usize {
        match self {
            Value::Text(t) | Value::Json(t) => alloc(t.capacity()),
            _ => 0,
        }
    }
}
impl Codec for OrdVal {
    fn put(&self, w: &mut Writer) {
        w.value(&self.0)
    }
    fn take(r: &mut Reader) -> Option<Self> {
        r.value().map(OrdVal)
    }
    fn heap(&self) -> usize {
        self.0.heap()
    }
}
/// As the list it stands for.
impl Codec for Entry {
    fn put(&self, w: &mut Writer) {
        w.u32(self.len() as u32);
        for v in self.iter() {
            v.put(w);
        }
    }
    fn take(r: &mut Reader) -> Option<Self> {
        let n = r.u32()? as usize;
        if n == 1 {
            return OrdVal::take(r).map(Entry::One);
        }
        if n > r.b.len() - r.at {
            return None;
        }
        (0..n).map(|_| OrdVal::take(r)).collect::<Option<Vec<_>>>().map(Entry::Many)
    }
    fn heap(&self) -> usize {
        match self {
            Entry::One(v) => v.heap(),
            Entry::Many(v) => v.heap(),
        }
    }
}
impl<A: Codec, B: Codec> Codec for (A, B) {
    fn after(&self, first: &Self) -> Option<usize> {
        if self.0.after(&first.0) == Some(0) { self.1.after(&first.1) } else { None }
    }
    fn put(&self, w: &mut Writer) {
        self.0.put(w);
        self.1.put(w);
    }
    fn take(r: &mut Reader) -> Option<Self> {
        Some((A::take(r)?, B::take(r)?))
    }
    fn heap(&self) -> usize {
        self.0.heap() + self.1.heap()
    }
}
impl<T: Codec> Codec for Option<T> {
    fn put(&self, w: &mut Writer) {
        match self {
            None => w.u8(0),
            Some(v) => {
                w.u8(1);
                v.put(w);
            }
        }
    }
    fn take(r: &mut Reader) -> Option<Self> {
        match r.u8()? {
            0 => Some(None),
            1 => Some(Some(T::take(r)?)),
            _ => None,
        }
    }
    fn heap(&self) -> usize {
        self.as_ref().map_or(0, T::heap)
    }
}
impl<T: Codec> Codec for Vec<T> {
    fn fetch(&self, deep: bool) {
        if deep {
            self.iter().take(16).for_each(|x| x.fetch(false));
        } else {
            let bytes = std::mem::size_of_val(&self[..]).min(512);
            (0..bytes).step_by(64).for_each(|n| crate::alloc::fetch((self.as_ptr() as *const u8).wrapping_add(n)));
        }
    }
    fn put(&self, w: &mut Writer) {
        w.u32(self.len() as u32);
        for v in self {
            v.put(w);
        }
    }
    fn take(r: &mut Reader) -> Option<Self> {
        let n = r.u32()? as usize;
        // Each entry takes a byte at least: a count past the bytes left is damage.
        if n > r.b.len() - r.at {
            return None;
        }
        (0..n).map(|_| T::take(r)).collect()
    }
    fn heap(&self) -> usize {
        alloc(self.capacity() * std::mem::size_of::<T>()) + self.iter().map(T::heap).sum::<usize>()
    }
}

/// As a `Vec` of the same is written.
impl<T: Codec + Copy + Default, const N: usize> Codec for crate::short::Short<T, N> {
    /// Rows of one table under one owner: as far as their ids are apart.
    fn after(&self, first: &Self) -> Option<usize> {
        let (last, above) = self.split_last()?;
        let (from, over) = first.split_last()?;
        let same = above.len() == over.len() && above.iter().zip(over).all(|(a, b)| a.after(b) == Some(0));
        if same { last.after(from) } else { None }
    }
    fn put(&self, w: &mut Writer) {
        w.u32(self.len() as u32);
        self.iter().for_each(|v| v.put(w));
    }
    fn take(r: &mut Reader) -> Option<Self> {
        let n = r.u32()? as usize;
        if n > r.b.len() - r.at {
            return None;
        }
        (0..n).map(|_| T::take(r)).collect()
    }
    fn heap(&self) -> usize {
        alloc(self.heap_bytes())
    }
}

// ---- Sealing ----------------------------------------------------------------

enum Seal {
    Plain,
    #[cfg(feature = "crypto")]
    Aes(aws_lc_rs::aead::LessSafeKey),
}

/// The keys a page file is sealed with, if the database is sealed.
#[derive(Clone, Default)]
pub struct Keys {
    #[cfg(feature = "crypto")]
    pub keys: Option<Arc<crate::sealed::Keys>>,
}

impl Keys {
    pub fn plain() -> Keys {
        Keys::default()
    }
    #[cfg(feature = "crypto")]
    pub fn sealed(keys: crate::sealed::Keys) -> Keys {
        Keys { keys: Some(Arc::new(keys)) }
    }
    fn is_sealed(&self) -> bool {
        #[cfg(feature = "crypto")]
        return self.keys.is_some();
        #[cfg(not(feature = "crypto"))]
        false
    }
}

fn aad(id: &[u8; 16], page: u64, gen: u32) -> [u8; 36] {
    let mut a = [0u8; 36];
    a[..8].copy_from_slice(MAGIC);
    a[8..24].copy_from_slice(id);
    a[24..32].copy_from_slice(&page.to_le_bytes());
    a[32..].copy_from_slice(&gen.to_le_bytes());
    a
}

impl Seal {
    /// A block's bytes on disk, padded to whole pages.
    fn close(&self, id: &[u8; 16], page: u64, gen: u32, body: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        match self {
            Seal::Plain => {
                let mut h = aad(id, page, gen).to_vec();
                h.extend(body);
                out.extend(sha256(&h));
                out.extend(body);
            }
            #[cfg(feature = "crypto")]
            Seal::Aes(key) => {
                use aws_lc_rs::aead::{Aad, Nonce};
                let nonce: [u8; 12] = crate::sealed::random()?;
                let mut sealed = body.to_vec();
                key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad(id, page, gen)), &mut sealed).map_err(|_| bad("sealing a block failed"))?;
                out.extend(nonce);
                out.extend([0u8; 4]); // the same framing as a plain block: 4 + 32 before the body
                out.extend([0u8; 16]);
                out.extend(sealed);
            }
        }
        let pages = out.len().div_ceil(PAGE);
        out.resize(pages * PAGE, 0);
        Ok(out)
    }

    fn overhead(&self) -> usize {
        match self {
            Seal::Plain => 4 + 32,
            #[cfg(feature = "crypto")]
            Seal::Aes(_) => 4 + 32 + 16,
        }
    }

    /// A block's plain bytes, from the pages it sits on.
    fn open(&self, id: &[u8; 16], page: u64, gen: u32, bytes: &[u8]) -> io::Result<Vec<u8>> {
        if bytes.len() < 36 {
            return Err(bad(format!("block at page {page} is cut short")));
        }
        let len = u32::from_le_bytes(bytes[..4].try_into().expect("four")) as usize;
        match self {
            Seal::Plain => {
                let body = bytes.get(36..36 + len).ok_or_else(|| bad(format!("block at page {page} is longer than its pages")))?;
                let mut h = aad(id, page, gen).to_vec();
                h.extend(body);
                if sha256(&h)[..] != bytes[4..36] {
                    return Err(bad(format!("block at page {page} fails its check: the page file is damaged")));
                }
                Ok(body.to_vec())
            }
            #[cfg(feature = "crypto")]
            Seal::Aes(key) => {
                use aws_lc_rs::aead::{Aad, Nonce};
                let nonce: [u8; 12] = bytes[4..16].try_into().expect("twelve");
                let mut sealed = bytes.get(36..36 + len + 16).ok_or_else(|| bad(format!("block at page {page} is longer than its pages")))?.to_vec();
                let plain = key
                    .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(aad(id, page, gen)), &mut sealed)
                    .map_err(|_| bad(format!("block at page {page} doesn't open: the page file is damaged")))?;
                Ok(plain.to_vec())
            }
        }
    }
}

// ---- The cache ----------------------------------------------------------------

type Cached = Arc<dyn Any + Send + Sync>;

/// Blocks read, up to `cap` bytes. When there is no room, the one put in
/// first goes, unless it was used since it was last passed over. Finding a
/// block only marks it, so a lookup changes nothing else.
struct Cache {
    cap: usize,
    used: usize,
    map: HashMap<Spot, Held, std::hash::BuildHasherDefault<SpotHash>>,
    /// In the order put in or passed over. One that was dropped may still be here.
    ring: VecDeque<Spot>,
    hits: u64,
    misses: u64,
}

struct Held {
    block: Cached,
    cost: usize,
    recent: bool,
}

/// Page numbers are the server's own, so nobody can pick ones that clash.
#[derive(Default)]
struct SpotHash(u64);

impl std::hash::Hasher for SpotHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        b.iter().for_each(|b| self.write_u64(*b as u64));
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        let x = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = x ^ (x >> 32);
    }
}

impl Cache {
    fn new(cap: usize) -> Cache {
        Cache { cap, used: 0, map: HashMap::default(), ring: VecDeque::new(), hits: 0, misses: 0 }
    }

    fn get(&mut self, page: Spot) -> Option<Cached> {
        let e = self.map.get_mut(&page)?;
        e.recent = true;
        self.hits += 1;
        Some(e.block.clone())
    }

    fn drop_page(&mut self, page: Spot) -> Option<Held> {
        let e = self.map.remove(&page)?;
        self.used -= e.cost;
        if self.ring.len() > 2 * self.map.len() + 64 {
            let map = &self.map;
            self.ring.retain(|p| map.contains_key(p));
        }
        Some(e)
    }

    /// Gives what had to go, to be let go of once the cache isn't held.
    #[must_use]
    fn put(&mut self, page: Spot, block: Cached, cost: usize) -> Vec<Held> {
        let mut gone = Vec::new();
        match self.map.insert(page, Held { block, cost, recent: false }) {
            Some(old) => {
                self.used -= old.cost;
                gone.push(old);
            }
            None => self.ring.push_back(page),
        }
        self.used += cost;
        // The block just read is kept, however large.
        while self.used > self.cap && self.map.len() > 1 {
            let Some(p) = self.ring.pop_front() else { break };
            let Some(e) = self.map.get_mut(&p) else { continue };
            if p == page || std::mem::take(&mut e.recent) {
                self.ring.push_back(p);
                continue;
            }
            gone.extend(self.map.remove(&p));
            self.used -= gone.last().expect("just taken out").cost;
        }
        gone
    }
}

/// A large cache is in parts, each with a lock of its own, so that readers
/// seldom wait for one another.
const PARTS: usize = 16;
const PARTED: usize = 16 << 20;

/// How the cache has done: blocks found in it, blocks read from disk, bytes held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheUse {
    pub hits: u64,
    pub misses: u64,
    pub bytes: usize,
    /// Lists of blocks read from disk, and the bytes of those kept outside the cache.
    pub lists: u64,
    pub listed: usize,
}

// ---- A page file open for reading -------------------------------------------------

pub struct PageFile {
    file: File,
    id: [u8; 16],
    seal: Seal,
    key_header: Vec<u8>,
    cache: Vec<Mutex<Cache>>,
    pub path: PathBuf,
    meta: Mutex<Meta>,
    lists: AtomicU64,
    /// Bytes of lists kept for good, and the most there may be.
    listed: Arc<AtomicUsize>,
    listed_cap: usize,
}

/// Where the file stands: what changes at each checkpoint that adds to it.
#[derive(Clone, Debug, Default)]
struct Meta {
    /// The counter of the header copy in use, and which copy it is.
    gen: u64,
    slot: u64,
    /// The highest counter a checkpoint has set out with: past `gen` when one failed.
    tried: u64,
    /// The first page after everything in use.
    end: u64,
    /// Pages before it that nothing in use names.
    free: Free,
    tail: Ref,
    /// Where each run's lists are: to free a run no map stands on any more.
    roots: HashMap<String, Vec<Ref>>,
}

/// A block's first page and the checkpoint that wrote it: what the cache knows
/// it by. Pages are used again while a reader may still put the block that
/// was there before in the cache.
type Spot = (u64, u32);

/// Where a block is: its pages, the checkpoint that wrote it, and how many
/// entries it holds (for a list, how many the blocks it names hold).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ref {
    page: u64,
    pages: u32,
    gen: u32,
    count: u64,
}

impl Ref {
    fn spot(&self) -> Spot {
        (self.page, self.gen)
    }
    fn put(&self, w: &mut Writer) {
        w.u64(self.page);
        w.u32(self.pages);
        w.u32(self.gen);
        w.u64(self.count);
    }
    fn take(r: &mut Reader) -> Option<Ref> {
        Some(Ref { page: r.u64()?, pages: r.u32()?, gen: r.u32()?, count: r.u64()? })
    }
    fn within(&self, end: u64) -> bool {
        self.page >= FIRST_BLOCK && self.pages > 0 && self.count > 0 && self.page.checked_add(self.pages as u64).is_some_and(|e| e <= end)
    }
}

/// Free pages, as stretches that don't touch one another.
#[derive(Clone, Debug, Default)]
struct Free {
    /// Where each starts, and its length.
    at: BTreeMap<u64, u64>,
    /// The same by length.
    by_len: BTreeSet<(u64, u64)>,
    pages: u64,
}

impl Free {
    fn cut_out(&mut self, start: u64) -> Option<u64> {
        let len = self.at.remove(&start)?;
        self.by_len.remove(&(len, start));
        self.pages -= len;
        Some(len)
    }

    /// Free pages. False if some of them already are.
    fn add(&mut self, mut start: u64, mut len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let before = self.at.range(..=start).next_back().map(|(s, l)| (*s, *l));
        let after = self.at.range(start..).next().map(|(s, _)| *s);
        if before.is_some_and(|(s, l)| s + l > start) || after.is_some_and(|s| s < start + len) {
            return false;
        }
        if let Some((s, l)) = before.filter(|(s, l)| s + l == start) {
            self.cut_out(s);
            (start, len) = (s, l + len);
        }
        if after == Some(start + len) {
            len += self.cut_out(start + len).expect("just seen");
        }
        self.at.insert(start, len);
        self.by_len.insert((len, start));
        self.pages += len;
        true
    }

    /// `n` pages side by side, from the longest stretch: blocks written one
    /// after another then lie side by side while they can.
    fn take(&mut self, n: u64) -> Option<u64> {
        let (len, start) = *self.by_len.last().filter(|(l, _)| *l >= n)?;
        self.cut_out(start);
        self.add(start + n, len - n);
        Some(start)
    }
}

impl PageFile {
    fn meta(&self) -> std::sync::MutexGuard<'_, Meta> {
        self.meta.lock().expect("meta")
    }

    pub fn size(&self) -> u64 {
        self.meta().end * PAGE as u64
    }

    /// Pages in use, and pages before the end of those that are free. Pages
    /// past that end, left by a checkpoint that never wrote its header copy,
    /// aren't counted: the next checkpoint that adds to the file cuts them off.
    pub fn pages(&self) -> (u64, u64) {
        let m = self.meta();
        (m.end - m.free.pages, m.free.pages)
    }

    /// The header copy in use: its counter and which copy, 0 or 1.
    pub fn header_in_use(&self) -> (u64, u64) {
        let m = self.meta();
        (m.gen, m.slot)
    }

    fn read_block(&self, at: &Ref) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; at.pages as usize * PAGE];
        self.file.read_exact_at(&mut buf, at.page * PAGE as u64)?;
        self.seal.open(&self.id, at.page, at.gen, &buf)
    }

    /// A list of blocks, each first key as bytes.
    fn read_list(&self, at: &Ref) -> io::Result<Vec<(Vec<u8>, Ref)>> {
        let body = self.read_block(at)?;
        let mut r = Reader::new(&body);
        let mut out = Vec::new();
        let mut read = || {
            for _ in 0..r.u32()? {
                let first = take_bytes(&mut r)?;
                out.push((first, Ref::take(&mut r)?));
            }
            r.done().then_some(())
        };
        read().filter(|_| !out.is_empty() && out.iter().map(|(_, b)| b.count).sum::<u64>() == at.count).ok_or_else(|| bad(format!("the list at page {} can't be read", at.page)))?;
        Ok(out)
    }

    /// A block or list of a file in use fails its check. The database can't
    /// answer from it: this ends the statement, and the next opening checks
    /// the whole file and replays the log if it must.
    fn suspect(&self, run: &str, e: io::Error) -> ! {
        let _ = std::fs::write(suspect_mark(&self.path), format!("run {run}: {e}\n"));
        panic!("{}: run {run}: {e}. Restart the server: it will check the file, and rebuild it from the log if it must", self.path.display())
    }

    pub fn cache_use(&self) -> CacheUse {
        let mut u = CacheUse { lists: self.lists.load(Relaxed), listed: self.listed.load(Relaxed), ..Default::default() };
        for c in &self.cache {
            let c = c.lock().expect("cache");
            (u.hits, u.misses, u.bytes) = (u.hits + c.hits, u.misses + c.misses, u.bytes + c.used);
        }
        u
    }

    /// The part of the cache a block is in.
    fn cache(&self, at: Spot) -> std::sync::MutexGuard<'_, Cache> {
        self.cache[(at.0 % self.cache.len() as u64) as usize].lock().expect("cache")
    }

    /// Empty the cache: for checks that time reads from disk.
    pub fn drop_cache(&self) {
        for c in &self.cache {
            let mut c = c.lock().expect("cache");
            c.map.clear();
            c.ring.clear();
            c.used = 0;
        }
    }

    /// Read every block: that it passes its check, holds what its list says,
    /// and shares no page with another or with the free ones.
    pub fn check(&self) -> io::Result<()> {
        let m = self.meta().clone();
        let mut used = m.free.clone();
        let mut count = |at: &Ref| {
            if !at.within(m.end) {
                return Err(bad("a block of the page file lies outside it"));
            }
            used.add(at.page, at.pages as u64).then_some(()).ok_or_else(|| bad("two blocks of the page file share a page"))
        };
        count(&m.tail)?;
        for (name, lists) in &m.roots {
            for l in lists {
                count(l)?;
                for (_, b) in self.read_list(l)? {
                    count(&b)?;
                    let body = self.read_block(&b)?;
                    if body.get(..4) != Some(&(b.count as u32).to_le_bytes()[..]) {
                        return Err(bad(format!("run {name}: block at page {} doesn't hold the entries its list says", b.page)));
                    }
                }
            }
        }
        if used.pages != m.end - FIRST_BLOCK {
            return Err(bad(format!("{} pages of the page file are neither used nor free", m.end - FIRST_BLOCK - used.pages.min(m.end - FIRST_BLOCK))));
        }
        Ok(())
    }
}

/// The mark left beside a page file that failed while it was in use.
pub fn suspect_mark(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".suspect");
    PathBuf::from(p)
}

fn take_bytes(r: &mut Reader) -> Option<Vec<u8>> {
    let n = r.u32()? as usize;
    let at = r.at;
    r.at = at.checked_add(n).filter(|e| *e <= r.b.len())?;
    Some(r.b[at..r.at].to_vec())
}

/// A run as the tail has it: where its lists are.
struct RunDir {
    len: u64,
    lists: Vec<ListAt>,
}

struct ListAt {
    /// The first key of its first block.
    first: Vec<u8>,
    at: Ref,
    /// How many blocks it names.
    blocks: u32,
    /// What it holds, if that is in memory: an `Arc<Listed<K>>`.
    held: Option<Cached>,
}

/// One header copy.
struct Head {
    sealed: u8,
    id: [u8; 16],
    gen: u64,
    tail_page: u64,
    tail_pages: u32,
    key_header: Vec<u8>,
}

impl Head {
    fn bytes(&self) -> Vec<u8> {
        let mut h = Writer(MAGIC.to_vec());
        h.u32(VERSION);
        h.u32(PAGE as u32);
        h.u8(self.sealed);
        h.0.extend(self.id);
        h.u64(self.gen);
        h.u64(self.tail_page);
        h.u32(self.tail_pages);
        h.u32(self.key_header.len() as u32);
        h.0.extend(&self.key_header);
        let sum = sha256(&h.0);
        h.0.extend(sum);
        h.0.resize(PAGE, 0);
        h.0
    }

    fn read(head: &[u8]) -> io::Result<Head> {
        let mut r = Reader::new(head);
        if r.b.get(..8) != Some(&MAGIC[..]) {
            return Err(bad("not a BeengaDB page file"));
        }
        r.at = 8;
        let cut = || bad("header cut short");
        let version = r.u32().ok_or_else(cut)?;
        let page_size = r.u32().ok_or_else(cut)?;
        if version != VERSION || page_size as usize != PAGE {
            return Err(bad(format!("page file version {version} with {page_size}-byte pages, which this build doesn't read")));
        }
        let sealed = r.u8().ok_or_else(cut)?;
        let mut id = [0u8; 16];
        for b in &mut id {
            *b = r.u8().ok_or_else(cut)?;
        }
        let gen = r.u64().ok_or_else(cut)?;
        let tail_page = r.u64().ok_or_else(cut)?;
        let tail_pages = r.u32().ok_or_else(cut)?;
        let key_len = r.u32().ok_or_else(cut)? as usize;
        let key_at = r.at;
        r.at = r.at.checked_add(key_len).filter(|e| *e + 32 <= PAGE).ok_or_else(cut)?;
        let end = r.at;
        if sha256(&head[..end])[..] != head[end..end + 32] {
            return Err(bad("the page file's header fails its check"));
        }
        Ok(Head { sealed, id, gen, tail_page, tail_pages, key_header: head[key_at..end].to_vec() })
    }
}

/// A page file opened and checked: its catalog, and its runs to take.
pub struct Opened {
    pub file: Arc<PageFile>,
    /// What the database saved beside the runs: its catalog and log mark.
    pub tail: Vec<u8>,
    runs: HashMap<String, RunDir>,
}

impl Opened {
    /// Open a page file. `cache` is the most bytes of blocks to keep in
    /// memory. A file of up to `check` bytes is read once from start to end
    /// and every block checked, as is one marked as suspect.
    pub fn open(path: &Path, keys: &Keys, cache: usize, check: u64) -> io::Result<Opened> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        if size < PAGE as u64 * FIRST_BLOCK || size % PAGE as u64 != 0 {
            return Err(bad(format!("a page file of {size} bytes, not whole pages")));
        }
        let mut heads = vec![0u8; PAGE * 2];
        file.read_exact_at(&mut heads, 0)?;
        // Copy A is written by every fresh file. Copy B is all zeros until
        // the first checkpoint that adds to the file. A copy that fails its
        // check is one a crash cut short, or damage: the other copy, if it
        // checks, names the checkpoint before, whose pages the one cut short
        // didn't write to, and the log after it is replayed.
        let a = Head::read(&heads[..PAGE]);
        let b = if heads[PAGE..].iter().all(|x| *x == 0) { None } else { Some(Head::read(&heads[PAGE..])) };
        let (head, slot) = match (a, b) {
            (Ok(a), Some(Ok(b))) if b.gen > a.gen => (b, 1),
            (Ok(a), _) => (a, 0),
            (Err(_), Some(Ok(b))) => (b, 1),
            (Err(e), _) => return Err(e),
        };
        let seal = match (head.sealed, keys.is_sealed()) {
            (0, false) => Seal::Plain,
            (0, true) => return Err(bad("the page file isn't sealed but the database is: it won't be used")),
            (1, false) => return Err(bad("the page file is sealed: it needs the database's keys")),
            #[cfg(feature = "crypto")]
            (1, true) => Seal::Aes(crate::sealed::unlock(&head.key_header, keys.keys.as_ref().expect("sealed"))?),
            (s, _) => return Err(bad(format!("page file sealing {s}, which this build doesn't know"))),
        };
        let tail_at = Ref { page: head.tail_page, pages: head.tail_pages, gen: head.gen as u32, count: 1 };
        let whole = size / PAGE as u64;
        if !tail_at.within(whole) {
            return Err(bad("the tail block is past the end of the page file"));
        }
        let mut pf = PageFile::new(file, head.id, seal, head.key_header, cache, path.to_path_buf(), Meta::default());
        let tail = pf.read_block(&tail_at)?;
        let mut r = Reader::new(&tail);
        let (blob, end, free, runs) = read_tail(&mut r).ok_or_else(|| bad("the page file's tail can't be read"))?;
        if end > whole || !tail_at.within(end) {
            return Err(bad(format!("the page file should be {end} pages and is {whole}")));
        }
        for (name, dir) in &runs {
            if dir.lists.iter().any(|l| !l.at.within(end)) {
                return Err(bad("a list of the page file lies outside it"));
            }
            let held: u64 = dir.lists.iter().map(|l| l.at.count).sum();
            if held != dir.len {
                return Err(bad(format!("run {name} says {} entries and its blocks hold {held}", dir.len)));
            }
        }
        pf.meta = Mutex::new(Meta { gen: head.gen, slot, tried: head.gen, end, free, tail: tail_at, roots: roots_of(&runs) });
        let mark = suspect_mark(path);
        if size <= check || mark.exists() {
            pf.check()?;
            let _ = std::fs::remove_file(mark);
        }
        Ok(Opened { file: Arc::new(pf), tail: blob, runs })
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.runs.keys().cloned().collect();
        v.sort();
        v
    }

    /// One run, to put under a layered map. The first keys of its lists are read now.
    pub fn take<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, name: &str) -> io::Result<Run<K, V>> {
        let dir = self.runs.remove(name).ok_or_else(|| bad(format!("the page file has no run {name}")))?;
        let mut lists: Vec<List<K>> = Vec::with_capacity(dir.lists.len());
        for l in dir.lists {
            let first = key_of(&l.first).ok_or_else(|| bad(format!("a first key in run {name} can't be read")))?;
            if lists.last().is_some_and(|p| p.first >= first) {
                return Err(bad(format!("run {name} is out of order")));
            }
            let held = OnceLock::new();
            if let Some(Ok(h)) = l.held.map(|h| h.downcast::<Listed<K>>()) {
                let _ = held.set(h);
            }
            lists.push(List { first, at: l.at, blocks: l.blocks, held });
        }
        Ok(Run { file: self.file.clone(), name: name.to_string(), lists, len: dir.len, _v: PhantomData })
    }

    /// Runs nobody took: a page file from another build, or damage.
    pub fn left(&self) -> Vec<String> {
        let mut v: Vec<String> = self.runs.keys().cloned().collect();
        v.sort();
        v
    }
}

type Tail = (Vec<u8>, u64, Free, HashMap<String, RunDir>);

fn read_tail(r: &mut Reader) -> Option<Tail> {
    let blob = take_bytes(r)?;
    let end = r.u64()?;
    let mut free = Free::default();
    for _ in 0..r.u32()? {
        let (start, len) = (r.u64()?, r.u64()?);
        if start < FIRST_BLOCK || len == 0 || start.checked_add(len)? > end || !free.add(start, len) {
            return None;
        }
    }
    let mut runs = HashMap::new();
    for _ in 0..r.u32()? {
        let name = r.str()?;
        let len = r.u64()?;
        let mut lists = Vec::new();
        for _ in 0..r.u32()? {
            lists.push(ListAt { first: take_bytes(r)?, at: Ref::take(r)?, blocks: r.u32()?, held: None });
        }
        if runs.insert(name, RunDir { len, lists }).is_some() {
            return None;
        }
    }
    // The tail is given whole pages before its length is known.
    r.done().then_some((blob, end, free, runs))
}

fn roots_of<'a>(runs: impl IntoIterator<Item = (&'a String, &'a RunDir)>) -> HashMap<String, Vec<Ref>> {
    runs.into_iter().map(|(n, d)| (n.clone(), d.lists.iter().map(|l| l.at).collect())).collect()
}

fn key_of<K: Codec>(b: &[u8]) -> Option<K> {
    let mut r = Reader::new(b);
    K::take(&mut r).filter(|_| r.done())
}

// ---- A run: one sorted map on pages ------------------------------------------------

/// A list of blocks in memory.
struct Listed<K> {
    blocks: Vec<(K, Ref)>,
    /// When it is kept outside the cache: its bytes, and where they are counted.
    counted: Option<(usize, Arc<AtomicUsize>)>,
}

impl<K> Drop for Listed<K> {
    fn drop(&mut self) {
        if let Some((n, sum)) = &self.counted {
            sum.fetch_sub(*n, Relaxed);
        }
    }
}

struct List<K> {
    first: K,
    at: Ref,
    blocks: u32,
    /// Kept for as long as the list is, while there is room for it: a lookup
    /// then reads it with no lock.
    held: OnceLock<Arc<Listed<K>>>,
}

pub struct Run<K, V> {
    file: Arc<PageFile>,
    name: String,
    lists: Vec<List<K>>,
    len: u64,
    _v: PhantomData<fn() -> V>,
}

type Block<K, V> = Arc<Vec<(K, V)>>;

/// How many keys are looked up side by side (`Base::each_of`).
const AT_ONCE: usize = 16;

impl PageFile {
    fn new(file: File, id: [u8; 16], seal: Seal, key_header: Vec<u8>, cache: usize, path: PathBuf, meta: Meta) -> PageFile {
        let parts = if cache >= PARTED { PARTS } else { 1 };
        let parts = (0..parts).map(|_| Mutex::new(Cache::new(cache / parts))).collect();
        PageFile { file, id, seal, key_header, cache: parts, path, meta: Mutex::new(meta), lists: AtomicU64::new(0), listed: Default::default(), listed_cap: (cache / 4).max(1 << 16) }
    }

    /// Room for a list to be kept outside the cache, taken if there is any.
    fn count_list(&self, cost: usize) -> Option<(usize, Arc<AtomicUsize>)> {
        self.listed.try_update(Relaxed, Relaxed, |n| (n + cost <= self.listed_cap).then_some(n + cost)).ok().map(|_| (cost, self.listed.clone()))
    }
}

fn list_cost<K: Codec>(l: &[(K, Ref)]) -> usize {
    alloc(std::mem::size_of_val(l)) + l.iter().map(|(k, _)| k.heap()).sum::<usize>() + 64
}

impl<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static> Run<K, V> {
    /// The blocks named by list `i`.
    fn list(&self, i: usize) -> Arc<Listed<K>> {
        let l = &self.lists[i];
        if let Some(h) = l.held.get() {
            return h.clone();
        }
        if let Some(Ok(h)) = self.file.cache(l.at.spot()).get(l.at.spot()).map(|h| h.downcast::<Listed<K>>()) {
            return h;
        }
        let read = self.file.read_list(&l.at).unwrap_or_else(|e| self.file.suspect(&self.name, e));
        self.file.lists.fetch_add(1, Relaxed);
        let blocks: Option<Vec<(K, Ref)>> = read.into_iter().map(|(k, b)| Some((key_of(&k)?, b))).collect();
        let blocks = blocks.filter(|b| b.len() == l.blocks as usize && b[0].0 == l.first && b.windows(2).all(|w| w[0].0 < w[1].0)).unwrap_or_else(|| self.file.suspect(&self.name, bad(format!("the list at page {} isn't the run's", l.at.page))));
        let cost = list_cost(&blocks);
        let counted = self.file.count_list(cost);
        let keep = counted.is_some();
        let h = Arc::new(Listed { blocks, counted });
        if keep {
            return l.held.get_or_init(|| h).clone();
        }
        let _gone = self.file.cache(l.at.spot()).put(l.at.spot(), h.clone(), cost);
        h
    }

    /// The entries of a block.
    fn block(&self, at: &Ref) -> Block<K, V> {
        let page = at.page;
        {
            let mut c = self.file.cache(at.spot());
            if let Some(Ok(b)) = c.get(at.spot()).map(|b| b.downcast::<Vec<(K, V)>>()) {
                return b;
            }
        }
        let bytes = self.file.read_block(at).unwrap_or_else(|e| self.file.suspect(&self.name, e));
        let mut r = Reader::new(&bytes);
        let mut read = || {
            let n = r.u32()? as usize;
            let mut v = Vec::with_capacity(n.min(bytes.len()));
            for _ in 0..n {
                v.push((K::take(&mut r)?, V::take(&mut r)?));
            }
            (n as u64 == at.count).then_some(v)
        };
        let v = read().unwrap_or_else(|| self.file.suspect(&self.name, bad(format!("block at page {page} can't be read"))));
        let cost = cost_of(&v);
        let b = Arc::new(v);
        let _gone = {
            let mut c = self.file.cache(at.spot());
            c.misses += 1;
            c.put(at.spot(), b.clone(), cost)
        };
        b
    }

    /// Where the block is whose keys would hold `k`, the last that starts at
    /// or before it: its list, and its place there.
    fn find(&self, k: &K, inclusive: bool) -> Option<(usize, usize)> {
        let starts = |first: &K| if inclusive { *first <= *k } else { *first < *k };
        let i = self.lists.partition_point(|l| starts(&l.first)).checked_sub(1)?;
        Some((i, self.list(i).blocks.partition_point(|b| starts(&b.0)) - 1))
    }

    /// The blocks from the one that may hold `lo` on.
    fn walk(&self, lo: Bound<&K>) -> Walk<'_, K, V> {
        let (i, at) = match lo {
            Bound::Unbounded => (0, 0),
            Bound::Included(k) | Bound::Excluded(k) => self.find(k, true).unwrap_or((0, 0)),
        };
        Walk { run: self, i, at, list: None }
    }

    pub fn file(&self) -> &Arc<PageFile> {
        &self.file
    }
}

/// The blocks of a run, one after another.
struct Walk<'a, K, V> {
    run: &'a Run<K, V>,
    i: usize,
    at: usize,
    list: Option<Arc<Listed<K>>>,
}

impl<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static> Iterator for Walk<'_, K, V> {
    type Item = Block<K, V>;

    fn next(&mut self) -> Option<Block<K, V>> {
        if self.i >= self.run.lists.len() {
            return None;
        }
        let l = self.list.get_or_insert_with(|| self.run.list(self.i));
        let b = l.blocks[self.at].1;
        self.at += 1;
        if self.at == l.blocks.len() {
            (self.i, self.at, self.list) = (self.i + 1, 0, None);
        }
        Some(self.run.block(&b))
    }
}

fn from_of<K: Ord, V>(b: &[(K, V)], lo: Bound<&K>) -> usize {
    match lo {
        Bound::Unbounded => 0,
        Bound::Included(k) => b.partition_point(|(x, _)| x < k),
        Bound::Excluded(k) => b.partition_point(|(x, _)| x <= k),
    }
}

fn inside<K: Ord>(k: &K, hi: Bound<&K>) -> bool {
    match hi {
        Bound::Unbounded => true,
        Bound::Included(h) => k <= h,
        Bound::Excluded(h) => k < h,
    }
}

/// Where a key is in a block. Rows mostly have ids with none missing between
/// them, so the place is guessed first.
fn place_of<K: Codec + Ord, V>(b: &[(K, V)], k: &K) -> Option<usize> {
    let guess = b.first().and_then(|(first, _)| k.after(first));
    if let Some(i) = guess.filter(|i| b.get(*i).is_some_and(|(x, _)| x == k)) {
        return Some(i);
    }
    b.binary_search_by(|(x, _)| x.cmp(k)).ok()
}

impl<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static> Base<K, V> for Run<K, V> {
    fn get(&self, k: &K) -> Option<V> {
        self.get_with(k, &V::clone)
    }

    fn for_each_in(&self, lo: Bound<&K>, hi: Bound<&K>, f: &mut dyn FnMut(&K, &V) -> bool) -> bool {
        for b in self.walk(lo) {
            // The first block may start before `lo`.
            for (k, v) in &b[from_of(&b, lo)..] {
                if !inside(k, hi) {
                    return true;
                }
                if !f(k, v) {
                    return false;
                }
            }
        }
        true
    }

    fn get_with(&self, k: &K, f: &dyn Fn(&V) -> V) -> Option<V> {
        let (i, at) = self.find(k, true)?;
        let b = self.block(&self.list(i).blocks[at].1);
        place_of(&b, k).map(|i| f(&b[i].1))
    }

    /// Each key in `AT_ONCE` steps behind each other, one step of all of them
    /// before the next: what one step needs from memory was asked for by the
    /// last, and comes for all at the same time.
    fn each_of(&self, keys: &[K], f: &mut dyn FnMut(usize, &V)) {
        for (n, some) in keys.chunks(AT_ONCE).enumerate() {
            let mut blocks: [Option<Block<K, V>>; AT_ONCE] = [const { None }; AT_ONCE];
            for (b, k) in blocks.iter_mut().zip(some) {
                *b = self.find(k, true).map(|(i, at)| self.block(&self.list(i).blocks[at].1));
                if let Some(b) = b {
                    crate::alloc::fetch(Arc::as_ptr(b));
                }
            }
            for b in blocks.iter().flatten() {
                crate::alloc::fetch(b.as_ptr());
            }
            for (b, k) in blocks.iter().zip(some) {
                if let Some((b, i)) = b.as_ref().and_then(|b| Some((b, k.after(&b.first()?.0)?))) {
                    crate::alloc::fetch(b.as_ptr().wrapping_add(i));
                }
            }
            let found: [Option<&V>; AT_ONCE] = std::array::from_fn(|i| blocks[i].as_ref().and_then(|b| place_of(b, some.get(i)?).map(|at| &b[at].1)));
            found.iter().flatten().for_each(|v| v.fetch(false));
            found.iter().flatten().for_each(|v| v.fetch(true));
            for (i, v) in found.iter().enumerate() {
                if let Some(v) = v {
                    f(n * AT_ONCE + i, v);
                }
            }
        }
    }

    fn finder<'a>(&'a self) -> crate::store::Finder<'a, K, V> {
        // The block of the last key: the next is often in it too.
        let mut last: Option<Block<K, V>> = None;
        Box::new(move |k, f| {
            let within = |b: &Block<K, V>| b.first().is_some_and(|x| x.0 <= *k) && b.last().is_some_and(|x| *k <= x.0);
            if !last.as_ref().is_some_and(within) {
                let Some((i, at)) = self.find(k, true) else { return false };
                last = Some(self.block(&self.list(i).blocks[at].1));
            }
            let b = last.as_ref().expect("a block");
            place_of(b, k).map(|i| f(&b[i].1)).is_some()
        })
    }

    fn range_with<'a>(&'a self, lo: Bound<&K>, hi: Bound<&K>, f: &'a dyn Fn(&V) -> V) -> Box<dyn Iterator<Item = (K, V)> + 'a> {
        Box::new(RunIter { walk: self.walk(lo), cur: None, ei: 0, lo: lo.cloned(), hi: hi.cloned(), done: false, f: Some(f) })
    }

    fn range<'a>(&'a self, lo: Bound<&K>, hi: Bound<&K>) -> Box<dyn Iterator<Item = (K, V)> + 'a> {
        Box::new(RunIter { walk: self.walk(lo), cur: None, ei: 0, lo: lo.cloned(), hi: hi.cloned(), done: false, f: None })
    }

    fn last_in(&self, lo: Bound<&K>, hi: Bound<&K>) -> Option<(K, V)> {
        let (i, at) = match hi {
            Bound::Unbounded => {
                let i = self.lists.len().checked_sub(1)?;
                (i, self.list(i).blocks.len() - 1)
            }
            Bound::Included(k) => self.find(k, true)?,
            Bound::Excluded(k) => self.find(k, false)?,
        };
        let b = self.block(&self.list(i).blocks[at].1);
        let n = b.partition_point(|(x, _)| inside(x, hi));
        let (k, v) = b.get(n.checked_sub(1)?)?;
        let fits = match lo {
            Bound::Unbounded => true,
            Bound::Included(l) => k >= l,
            Bound::Excluded(l) => k > l,
        };
        fits.then(|| (k.clone(), v.clone()))
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

struct RunIter<'a, K, V> {
    walk: Walk<'a, K, V>,
    cur: Option<Block<K, V>>,
    ei: usize,
    lo: Bound<K>,
    hi: Bound<K>,
    done: bool,
    /// Makes the value given from the one held; None gives a copy.
    f: Option<&'a dyn Fn(&V) -> V>,
}

impl<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static> Iterator for RunIter<'_, K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<(K, V)> {
        while !self.done {
            if self.cur.is_none() {
                let Some(b) = self.walk.next() else { break };
                // The first block may start before `lo`.
                self.ei = from_of(&b, self.lo.as_ref());
                self.cur = Some(b);
            }
            let b = self.cur.as_ref().expect("a block");
            if let Some((k, v)) = b.get(self.ei) {
                if !inside(k, self.hi.as_ref()) {
                    break;
                }
                self.ei += 1;
                return Some((k.clone(), self.f.map_or_else(|| v.clone(), |f| f(v))));
            }
            self.cur = None;
        }
        self.done = true;
        None
    }
}

// ---- Writing a page file -------------------------------------------------------

/// Where a checkpoint writes: a fresh file, or the free pages and the end of the one in use.
enum Target {
    Fresh { new: PathBuf, seal: Seal },
    Adding { pf: Arc<PageFile> },
}

/// What a checkpoint wrote: blocks and pages written (lists, the tail block and
/// the header included), and blocks kept where they were.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub fresh: bool,
    pub blocks: u64,
    pub pages: u64,
    pub kept: u64,
}

pub struct PageWriter {
    file: File,
    target: Target,
    path: PathBuf,
    id: [u8; 16],
    key_header: Vec<u8>,
    next_page: u64,
    /// Free pages it may write to, and pages it leaves with nothing in use.
    free: Free,
    freed: Vec<Ref>,
    /// Runs of the file in use that a map written still stands on.
    used: HashSet<String>,
    gen: u64,
    slot: u64,
    runs: Vec<(String, RunDir)>,
    written: Written,
    /// Pages written since the last sync.
    unsynced: u64,
    /// Blocks written, as a reader would have them, for the cache: what was
    /// changed last is likely to be read next. Up to `warm` bytes of them.
    fresh: Vec<(Spot, Cached, usize)>,
    warm: usize,
}

/// A run being written: entries waiting to be a block, blocks waiting to be a
/// list, and the lists written.
struct Pack<K, V> {
    body: Vec<u8>,
    count: u32,
    first: Option<K>,
    /// The same entries, while there is room for them in the cache.
    held: Vec<(K, V)>,
    blocks: Vec<(K, Ref)>,
    listed: usize,
    dir: RunDir,
}

impl<K, V> Pack<K, V> {
    /// Whether what waits is so little that it should take in what follows,
    /// though that didn't change: else blocks that shrink stay small for good.
    fn thin(&self) -> bool {
        self.count > 0 && self.body.len() < BLOCK_TARGET / 4
    }
    fn thin_list(&self) -> bool {
        !self.blocks.is_empty() && self.listed < BLOCK_TARGET / 4
    }
}

/// What a block takes in memory once read, not its bytes on disk: rows read
/// back are several times bigger.
fn cost_of<K: Codec, V: Codec>(v: &Vec<(K, V)>) -> usize {
    alloc(v.capacity() * std::mem::size_of::<(K, V)>()) + v.iter().map(|(k, x)| k.heap() + x.heap()).sum::<usize>() + 32
}

impl PageWriter {
    /// Start a page file beside `path`, as `path` with ".new" added. Nothing
    /// changes at `path` until `finish` or `commit`.
    pub fn create(path: &Path, keys: &Keys) -> io::Result<PageWriter> {
        let mut new = path.as_os_str().to_owned();
        new.push(".new");
        let new = PathBuf::from(new);
        let file = OpenOptions::new().write(true).create(true).truncate(true).open(&new)?;
        let id = fresh_id()?;
        let (seal, key_header) = if keys.is_sealed() {
            #[cfg(feature = "crypto")]
            {
                let (h, k) = crate::sealed::new_data_key(&keys.keys.as_ref().expect("sealed").public())?;
                (Seal::Aes(k), h)
            }
            #[cfg(not(feature = "crypto"))]
            unreachable!()
        } else {
            (Seal::Plain, Vec::new())
        };
        let written = Written { fresh: true, ..Written::default() };
        Ok(PageWriter { file, target: Target::Fresh { new, seal }, path: path.to_path_buf(), id, key_header, next_page: FIRST_BLOCK, free: Free::default(), freed: Vec::new(), used: HashSet::new(), gen: 1, slot: 0, runs: Vec::new(), written, unsynced: 0, fresh: Vec::new(), warm: 0 })
    }

    /// Add to the page file in use: maps whose base is a run of this file
    /// keep the blocks their changes don't touch. Nothing a reader of the
    /// file uses changes until `commit` writes the other header copy.
    /// Pages past the end in use are left from a checkpoint that never
    /// finished: no header names them, and they are cut off.
    pub fn extend(pf: &Arc<PageFile>) -> io::Result<PageWriter> {
        let file = OpenOptions::new().write(true).open(&pf.path)?;
        let mut now = pf.meta();
        if now.tried > now.gen {
            // One before this failed, perhaps with its header copy already on
            // disk. That copy goes first: this one writes over its pages.
            file.write_all_at(&[0u8; PAGE], (1 - now.slot) * PAGE as u64)?;
            file.sync_all()?;
        }
        now.tried = now.tried.max(now.gen) + 1;
        let m = now.clone();
        drop(now);
        file.set_len(m.end * PAGE as u64)?;
        Ok(PageWriter {
            file,
            target: Target::Adding { pf: pf.clone() },
            path: pf.path.clone(),
            id: pf.id,
            key_header: pf.key_header.clone(),
            next_page: m.end,
            free: m.free,
            freed: vec![m.tail],
            used: HashSet::new(),
            gen: m.tried,
            slot: 1 - m.slot,
            runs: Vec::new(),
            written: Written::default(),
            unsynced: 0,
            fresh: Vec::new(),
            warm: 0,
        })
    }

    /// Leave up to this many bytes of what is written in the file's cache.
    pub fn warm(&mut self, bytes: usize) {
        self.warm = bytes;
    }

    fn seal(&self) -> &Seal {
        match &self.target {
            Target::Fresh { seal, .. } => seal,
            Target::Adding { pf } => &pf.seal,
        }
    }

    /// Pages to write to: free ones, or new ones at the end.
    fn room(&mut self, pages: u64) -> u64 {
        self.free.take(pages).unwrap_or_else(|| {
            self.next_page += pages;
            self.next_page - pages
        })
    }

    fn write_block(&mut self, body: &[u8], count: u64) -> io::Result<Ref> {
        let pages = (body.len() + self.seal().overhead()).div_ceil(PAGE) as u64;
        let page = self.room(pages);
        self.write_at(page, pages as u32, body, count)
    }

    fn write_at(&mut self, page: u64, pages: u32, body: &[u8], count: u64) -> io::Result<Ref> {
        let gen = self.gen as u32;
        let bytes = self.seal().close(&self.id, page, gen, body)?;
        assert!(bytes.len() <= pages as usize * PAGE, "a block past its pages");
        self.file.write_all_at(&bytes, page * PAGE as u64)?;
        self.written.blocks += 1;
        self.written.pages += pages as u64;
        self.unsynced += pages as u64;
        if self.unsynced >= SYNC_EVERY {
            // Not needed for safety, `commit` syncs: but one sync of all of it
            // keeps everyone who reads or writes the disk waiting.
            self.file.sync_data()?;
            self.unsynced = 0;
        }
        Ok(Ref { page, pages, gen, count })
    }

    /// Add one entry to the block being filled, writing that block first
    /// if the entry doesn't fit in it.
    fn add<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, pk: &mut Pack<K, V>, k: &K, v: &V) -> io::Result<()> {
        let target = BLOCK_TARGET - (self.seal().overhead() - 36);
        let mut e = Writer(Vec::new());
        k.put(&mut e);
        v.put(&mut e);
        if pk.count > 0 && pk.body.len() + e.0.len() > target {
            self.flush(pk)?;
        }
        if pk.count == 0 {
            pk.first = Some(k.clone());
        }
        pk.body.extend(e.0);
        pk.count += 1;
        if self.warm > 0 {
            pk.held.push((k.clone(), v.clone()));
        }
        Ok(())
    }

    /// Write the block being filled, if it holds anything.
    fn flush<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, pk: &mut Pack<K, V>) -> io::Result<()> {
        if pk.count == 0 {
            return Ok(());
        }
        pk.body[..4].copy_from_slice(&pk.count.to_le_bytes());
        let at = self.write_block(&pk.body, pk.count as u64)?;
        pk.body.clear();
        pk.body.resize(4, 0);
        pk.count = 0;
        let held = std::mem::take(&mut pk.held);
        if self.warm > 0 {
            let cost = cost_of(&held);
            self.warm = self.warm.saturating_sub(cost);
            self.fresh.push((at.spot(), Arc::new(held), cost));
        }
        let first = pk.first.take().expect("a block has a first key");
        self.name_block(pk, first, at)
    }

    /// Put a block in the list being filled, writing that list first if it is full.
    fn name_block<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, pk: &mut Pack<K, V>, first: K, at: Ref) -> io::Result<()> {
        let size = bytes_of(&first).len() + 28;
        if !pk.blocks.is_empty() && pk.listed + size > BLOCK_TARGET - (self.seal().overhead() - 36) {
            self.flush_list(pk)?;
        }
        pk.listed += size;
        pk.blocks.push((first, at));
        Ok(())
    }

    fn flush_list<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, pk: &mut Pack<K, V>) -> io::Result<()> {
        if pk.blocks.is_empty() {
            return Ok(());
        }
        let blocks = std::mem::take(&mut pk.blocks);
        pk.listed = 4;
        let mut w = Writer(Vec::new());
        w.u32(blocks.len() as u32);
        for (k, at) in &blocks {
            let k = bytes_of(k);
            w.u32(k.len() as u32);
            w.0.extend(k);
            at.put(&mut w);
        }
        let at = self.write_block(&w.0, blocks.iter().map(|(_, b)| b.count).sum())?;
        let counted = match &self.target {
            Target::Adding { pf } => pf.count_list(list_cost(&blocks)),
            Target::Fresh { .. } => None,
        };
        let (first, n) = (bytes_of(&blocks[0].0), blocks.len() as u32);
        let held = counted.map(|c| Arc::new(Listed { blocks, counted: Some(c) }) as Cached);
        pk.dir.len += at.count;
        pk.dir.lists.push(ListAt { first, at, blocks: n, held });
        Ok(())
    }

    /// The run under `map`, if it is one of the file this writer adds to.
    fn reusable<'m, K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&self, map: &'m Layered<K, V>) -> Option<&'m Run<K, V>> {
        let Target::Adding { pf } = &self.target else { return None };
        let run = map.base_any()?.downcast_ref::<Run<K, V>>()?;
        Arc::ptr_eq(&run.file, pf).then_some(run)
    }

    /// Write one sorted map as a run.
    ///
    /// Adding to a file, a map on a run of that file keeps each block whose
    /// keys hold no change: a block holds the keys from its first up to the
    /// next block's first, and the first block also every key below its own.
    /// Blocks with changes are read, merged with them, and written, side by
    /// side ones packed together. A list none of whose blocks changed is kept
    /// unread. Any other map is written whole.
    pub fn run<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, name: &str, map: &Layered<K, V>) -> io::Result<()> {
        self.run_over(name, map, &|_, _| false, &mut |_, _| None)
    }

    /// `run`, for a map whose stored values aren't all as they should be
    /// read: `now` gives what a value is to be, or None for as it is, and
    /// `due` whether that may be so for any key from the first given (or the
    /// start) up to the second (or the end).
    #[allow(clippy::type_complexity)]
    pub fn run_over<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(
        &mut self,
        name: &str,
        map: &Layered<K, V>,
        due: &dyn Fn(Option<&K>, Option<&K>) -> bool,
        now: &mut dyn FnMut(&K, &V) -> Option<V>,
    ) -> io::Result<()> {
        let mut pk = Pack { body: vec![0; 4], count: 0, first: None, held: Vec::new(), blocks: Vec::new(), listed: 4, dir: RunDir { len: 0, lists: Vec::new() } };
        match self.reusable(map).filter(|run| !run.lists.is_empty()) {
            None => {
                for (k, v) in map.iter() {
                    let new = now(&k, &v);
                    self.add(&mut pk, k.as_ref(), new.as_ref().unwrap_or(v.as_ref()))?;
                }
            }
            Some(run) => {
                self.used.insert(run.name.clone());
                let mut changes = map.changes().peekable();
                for (li, list) in run.lists.iter().enumerate() {
                    let above = run.lists.get(li + 1).map(|l| &l.first);
                    let below = (li > 0).then_some(&list.first);
                    let touched = changes.peek().is_some_and(|(k, _)| above.is_none_or(|u| *k < u)) || due(below, above);
                    if !touched && !pk.thin() && !(pk.count == 0 && pk.thin_list()) {
                        self.flush(&mut pk)?;
                        self.flush_list(&mut pk)?;
                        self.keep_list(&mut pk, list);
                        continue;
                    }
                    // If it turns out that none of its blocks has to be written, it stays.
                    let alone = pk.count == 0 && pk.blocks.is_empty();
                    let mut all_kept = true;
                    let blocks = run.list(li);
                    for (i, (first, at)) in blocks.blocks.iter().enumerate() {
                        let upper = blocks.blocks.get(i + 1).map(|b| &b.0).or(above);
                        let mut mine = Vec::new();
                        while let Some((k, _)) = changes.peek() {
                            if upper.is_some_and(|u| *k >= u) {
                                break;
                            }
                            mine.push(changes.next().expect("peeked"));
                        }
                        // Changes that leave every entry as it was, byte for
                        // byte, don't change the block: an id written again with
                        // the same key, an index entry taken out and put back.
                        // Keys are compared as bytes too: two keys can sort the
                        // same and not be the same values.
                        let ruled = due((li > 0 || i > 0).then_some(first), upper);
                        let thin = pk.thin();
                        let b = if mine.is_empty() && !ruled && !thin { None } else { Some(run.block(at)) };
                        let same = !ruled && !thin && b.as_ref().is_none_or(|b| {
                            mine.iter().all(|(k, change)| match (b.binary_search_by(|(x, _)| x.cmp(k)), change) {
                                (Ok(at), Some(v)) => bytes_of(&b[at].0) == bytes_of(*k) && bytes_of(&b[at].1) == bytes_of(v),
                                (Err(_), None) => true,
                                _ => false,
                            })
                        });
                        if same {
                            self.flush(&mut pk)?;
                            self.name_block(&mut pk, first.clone(), *at)?;
                            self.written.kept += 1;
                            continue;
                        }
                        all_kept = false;
                        self.freed.push(*at);
                        let b = b.expect("a block with changes was read");
                        let mut now = |k: &K, v: &V| if ruled { now(k, v) } else { None };
                        let mut at = 0;
                        for (k, change) in mine {
                            while at < b.len() && b[at].0 < *k {
                                let new = now(&b[at].0, &b[at].1);
                                self.add(&mut pk, &b[at].0, new.as_ref().unwrap_or(&b[at].1))?;
                                at += 1;
                            }
                            if at < b.len() && b[at].0 == *k {
                                at += 1; // memory's entry stands in for the block's
                            }
                            if let Some(v) = change {
                                let new = now(k, v);
                                self.add(&mut pk, k, new.as_ref().unwrap_or(v))?;
                            }
                        }
                        for (k, v) in &b[at..] {
                            let new = now(k, v);
                            self.add(&mut pk, k, new.as_ref().unwrap_or(v))?;
                        }
                    }
                    if alone && all_kept {
                        pk.blocks.clear();
                        pk.listed = 4;
                        self.written.kept -= blocks.blocks.len() as u64;
                        self.keep_list(&mut pk, list);
                    } else {
                        self.freed.push(list.at);
                    }
                }
            }
        }
        self.flush(&mut pk)?;
        self.flush_list(&mut pk)?;
        if pk.dir.len != map.len() {
            return Err(bad(format!("run {name}: {} entries written, the map says {}", pk.dir.len, map.len())));
        }
        self.runs.push((name.to_string(), pk.dir));
        Ok(())
    }

    /// Leave a list and its blocks where they are.
    fn keep_list<K: Codec + Ord + Clone + Send + Sync + 'static, V: Codec + Clone + Send + Sync + 'static>(&mut self, pk: &mut Pack<K, V>, l: &List<K>) {
        pk.dir.len += l.at.count;
        pk.dir.lists.push(ListAt { first: bytes_of(&l.first), at: l.at, blocks: l.blocks, held: l.held.get().map(|h| h.clone() as Cached) });
        self.written.kept += l.blocks as u64;
    }

    /// Write the tail and the header, make the file safe, and put it in
    /// place of the old one.
    pub fn finish(self, blob: &[u8]) -> io::Result<PathBuf> {
        let path = self.path.clone();
        self.commit(blob, 0)?;
        Ok(path)
    }

    /// Write the tail block and make everything written safe on disk; only
    /// then write the header copy that names it, and make that safe. A
    /// fresh file is then renamed over the old one. Gives the file open for
    /// reading, its runs ready to take, and what was written.
    pub fn commit(mut self, blob: &[u8], cache: usize) -> io::Result<(Opened, Written)> {
        // Runs that no map stands on any more: a table or an index that went,
        // or was made anew.
        if let Target::Adding { pf } = &self.target {
            let gone: Vec<Ref> = pf.meta().roots.iter().filter(|(n, _)| !self.used.contains(*n)).flat_map(|(_, l)| l.iter().copied()).collect();
            for l in gone {
                self.freed.push(l);
                self.freed.extend(pf.read_list(&l)?.iter().map(|(_, b)| *b));
            }
        }
        let runs = std::mem::take(&mut self.runs);
        let mut lists = Writer(Vec::new());
        lists.u32(runs.len() as u32);
        for (name, dir) in &runs {
            lists.str(name);
            lists.u64(dir.len);
            lists.u32(dir.lists.len() as u32);
            for l in &dir.lists {
                lists.u32(l.first.len() as u32);
                lists.0.extend(&l.first);
                l.at.put(&mut lists);
                lists.u32(l.blocks);
            }
        }
        // The tail names the free pages, and takes some itself: it is given
        // room for the most stretches there can be before they are known.
        let most = self.free.at.len() + self.freed.len() + 1;
        let tail_pages = (blob.len() + lists.0.len() + 16 + 16 * most + self.seal().overhead()).div_ceil(PAGE) as u64;
        let tail_page = self.room(tail_pages);
        // What this checkpoint replaces is free for the next one, not for this.
        let mut free = std::mem::take(&mut self.free);
        for r in &self.freed {
            if !free.add(r.page, r.pages as u64) {
                return Err(bad(format!("page {} was freed twice", r.page)));
            }
        }
        let mut end = self.next_page;
        if let Some((start, _)) = free.at.last_key_value().map(|(s, l)| (*s, *l)).filter(|(s, l)| s + l == end) {
            free.cut_out(start);
            end = start;
        }
        let mut t = Writer(Vec::new());
        t.u32(blob.len() as u32);
        t.0.extend(blob);
        t.u64(end);
        t.u32(free.at.len() as u32);
        for (start, len) in &free.at {
            t.u64(*start);
            t.u64(*len);
        }
        t.0.extend(lists.0);
        let tail = Ref { count: 1, ..self.write_at(tail_page, tail_pages as u32, &t.0, 1)? };
        // A file is whole pages, its last one too.
        let whole = self.next_page * PAGE as u64;
        if self.file.metadata()?.len() < whole {
            self.file.set_len(whole)?;
        }
        let sealed = match self.seal() {
            Seal::Plain => 0,
            #[cfg(feature = "crypto")]
            Seal::Aes(_) => 1,
        };
        let head = Head { sealed, id: self.id, gen: self.gen, tail_page, tail_pages: tail_pages as u32, key_header: self.key_header.clone() }.bytes();
        self.written.pages += 1;
        let meta = Meta { gen: self.gen, slot: self.slot, tried: self.gen, end, free, tail, roots: roots_of(runs.iter().map(|(n, d)| (n, d))) };
        let pf = match self.target {
            Target::Fresh { new, seal } => {
                self.file.write_all_at(&head, 0)?;
                self.file.write_all_at(&[0u8; PAGE], PAGE as u64)?;
                self.file.sync_all()?;
                std::fs::rename(&new, &self.path)?;
                if let Some(dir) = self.path.parent() {
                    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
                    File::open(dir)?.sync_all()?;
                }
                let file = File::open(&self.path)?;
                Arc::new(PageFile::new(file, self.id, seal, self.key_header, cache, self.path, meta))
            }
            Target::Adding { pf } => {
                // The blocks and the tail first: a header must never name
                // pages that aren't safe on disk.
                self.file.sync_all()?;
                self.file.write_all_at(&head, self.slot * PAGE as u64)?;
                self.file.sync_all()?;
                *pf.meta() = meta;
                pf
            }
        };
        // Readers go on meanwhile and need the cache too: it is held for one block at a time.
        for r in self.freed {
            let _gone = pf.cache(r.spot()).drop_page(r.spot());
        }
        for (at, block, cost) in self.fresh {
            let _gone = pf.cache(at).put(at, block, cost);
        }
        let o = Opened { file: pf, tail: blob.to_vec(), runs: runs.into_iter().collect() };
        Ok((o, self.written))
    }

    /// Give up: a half-written fresh file goes, and the old one stays. Pages
    /// added to the file in use are named by no header, and the next
    /// checkpoint writes over them.
    pub fn abandon(self) {
        if let Target::Fresh { new, .. } = &self.target {
            let _ = std::fs::remove_file(new);
        }
    }
}

// ---- Sent to another server ----------------------------------------------

const RUN: u8 = 1;
const BLOCK: u8 = 2;
const END: u8 = 3;

/// A page file's blocks, opened, one after another: for a server with keys of
/// its own to make the same file. The file must be one that is never written to.
pub struct Sending {
    file: Arc<PageFile>,
    runs: std::vec::IntoIter<(String, RunDir)>,
    lists: std::vec::IntoIter<ListAt>,
    blocks: std::vec::IntoIter<(Vec<u8>, Ref)>,
    tail: Option<Vec<u8>>,
}

impl Sending {
    pub fn new(o: Opened) -> Sending {
        let mut runs: Vec<_> = o.runs.into_iter().collect();
        runs.sort_by(|a, b| a.0.cmp(&b.0));
        Sending { file: o.file, runs: runs.into_iter(), lists: Vec::new().into_iter(), blocks: Vec::new().into_iter(), tail: Some(o.tail) }
    }

    /// The next piece. None after the last.
    pub fn next_piece(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let mut w = Writer(Vec::new());
            if let Some((first, at)) = self.blocks.next() {
                w.u8(BLOCK);
                w.u64(at.count);
                w.u32(first.len() as u32);
                w.0.extend(first);
                w.0.extend(self.file.read_block(&at)?);
                return Ok(Some(w.0));
            }
            if let Some(l) = self.lists.next() {
                self.blocks = self.file.read_list(&l.at)?.into_iter();
                continue;
            }
            if let Some((name, dir)) = self.runs.next() {
                w.u8(RUN);
                w.u64(dir.len);
                w.str(&name);
                self.lists = dir.lists.into_iter();
                return Ok(Some(w.0));
            }
            let Some(t) = self.tail.take() else { return Ok(None) };
            w.u8(END);
            w.0.extend(t);
            return Ok(Some(w.0));
        }
    }
}

/// A key as its bytes, for a block that is taken as it is.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Raw(Vec<u8>);

impl Codec for Raw {
    fn put(&self, w: &mut Writer) {
        w.0.extend(&self.0);
    }
    fn take(_: &mut Reader) -> Option<Raw> {
        None
    }
}

/// A page file made of the pieces another server sends.
pub struct Taking {
    w: PageWriter,
    run: Option<(String, u64, Pack<Raw, Raw>)>,
}

impl Taking {
    pub fn new(path: &Path, keys: &Keys) -> io::Result<Taking> {
        Ok(Taking { w: PageWriter::create(path, keys)?, run: None })
    }

    fn end_run(&mut self) -> io::Result<()> {
        let Some((name, len, mut pk)) = self.run.take() else { return Ok(()) };
        self.w.flush_list(&mut pk)?;
        if pk.dir.len != len {
            return Err(bad(format!("run {name}: {} entries came, and the other says {len}", pk.dir.len)));
        }
        self.w.runs.push((name, pk.dir));
        Ok(())
    }

    /// Take the next piece. The last gives what the other saved beside the
    /// runs: then the file is to be finished.
    pub fn take(&mut self, piece: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let short = || bad("a piece of a base that can't be read");
        let mut r = Reader::new(piece);
        match r.u8().ok_or_else(short)? {
            RUN => {
                self.end_run()?;
                let len = r.u64().ok_or_else(short)?;
                let name = r.str().filter(|_| r.done()).ok_or_else(short)?;
                self.run = Some((name, len, Pack { body: Vec::new(), count: 0, first: None, held: Vec::new(), blocks: Vec::new(), listed: 4, dir: RunDir { len: 0, lists: Vec::new() } }));
            }
            BLOCK => {
                let count = r.u64().ok_or_else(short)?;
                let first = take_bytes(&mut r).ok_or_else(short)?;
                let body = piece.get(1 + 8 + 4 + first.len()..).filter(|b| b.get(..4) == Some(&(count as u32).to_le_bytes()[..])).ok_or_else(short)?;
                let (_, _, pk) = self.run.as_mut().ok_or_else(short)?;
                let at = self.w.write_block(body, count)?;
                self.w.name_block(pk, Raw(first), at)?;
            }
            END => {
                self.end_run()?;
                return Ok(Some(piece[1..].to_vec()));
            }
            _ => return Err(short()),
        }
        Ok(None)
    }

    pub fn finish(self, blob: &[u8]) -> io::Result<()> {
        self.w.finish(blob).map(drop)
    }
}

fn bytes_of<T: Codec>(t: &T) -> Vec<u8> {
    let mut w = Writer(Vec::new());
    t.put(&mut w);
    w.0
}

fn fresh_id() -> io::Result<[u8; 16]> {
    #[cfg(feature = "crypto")]
    return crate::sealed::random();
    #[cfg(not(feature = "crypto"))]
    {
        // Unique, not secret: it only binds blocks to their file.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(io::Error::other)?.as_nanos();
        let mut b = [0u8; 16];
        b.copy_from_slice(&sha256(&[t.to_le_bytes(), (std::process::id() as u128).to_le_bytes()].concat())[..16]);
        Ok(b)
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn block() -> Cached {
        Arc::new(())
    }

    /// Blocks in use stay while others come and go; the cache is never over
    /// its size but by the one block just read; what goes is handed back.
    #[test]
    fn blocks_in_use_stay_and_the_rest_make_room() {
        let mut c = Cache::new(100);
        let mut gone = 0;
        for n in 0..1000u64 {
            gone += c.put((n, 1), block(), 10).len();
            assert!(c.used <= 100 && c.used == c.map.values().map(|h| h.cost).sum::<usize>());
            assert!(c.map.contains_key(&(n, 1)), "the one just read");
            assert!(c.get((0, 1)).is_some(), "used all along: after {n}");
            assert!(c.get((0, 2)).is_none(), "another checkpoint's");
        }
        assert_eq!((gone, c.map.len()), (990, 10));
        // Larger than all of it: kept, alone.
        assert_eq!(c.put((5000, 1), block(), 500).len(), 10);
        assert!(c.get((5000, 1)).is_some());
        assert_eq!((c.used, c.map.len()), (500, 1));
        assert_eq!(c.put((5001, 1), block(), 10).len(), 1);
        assert_eq!((c.used, c.map.len()), (10, 1));
    }

    /// A block put in twice counts once, and dropped ones leave nothing.
    #[test]
    fn dropped_blocks_leave_nothing() {
        let mut c = Cache::new(1 << 20);
        for n in 0..5000u64 {
            assert!(c.put((n, 1), block(), 10).is_empty());
            assert_eq!(c.put((n, 1), block(), 20).len(), 1);
            assert!(c.drop_page((n, 1)).is_some() && c.drop_page((n, 1)).is_none());
            assert!(c.ring.len() < 100, "{}", c.ring.len());
        }
        assert_eq!((c.used, c.map.len()), (0, 0));
    }

    /// A key is found, or found missing, whatever is missing around it: the
    /// guess is only where to look first.
    #[test]
    fn a_place_guessed_is_the_place_searched() {
        use crate::catalog::Key;
        assert_eq!(Key::from([(1, 9)]).after(&Key::from([(1, 4)])), Some(5));
        assert_eq!(Key::from([(1, 4)]).after(&Key::from([(1, 9)])), None);
        for other in [Key::from([(2, 9)]), Key::from([(1, 4), (1, 9)])] {
            assert_eq!(other.after(&Key::from([(1, 4)])), None, "another table, or a row owned");
        }
        assert_eq!(Key::from([(1, 4), (2, 9)]).after(&Key::from([(1, 5), (2, 1)])), None, "another owner");
        let key = |t: u32, id: u64| if t == 3 { Key::from([(1, id / 8), (3, id)]) } else { Key::from([(t, id)]) };
        for holes in [0u64, 1, 2, 3, 7] {
            let mut b: Vec<(Key, u64)> = (1..=3).flat_map(|t| (10..60u64).filter(|id| holes == 0 || id % (holes + 1) != 0).map(move |id| (key(t, id), id))).collect();
            b.sort();
            for t in 0..=4 {
                for id in 0..70 {
                    let k = key(t, id);
                    assert_eq!(place_of(&b, &k), b.iter().position(|(x, _)| *x == k), "{k:?}");
                }
            }
        }
        assert_eq!(place_of::<Key, ()>(&[], &key(1, 1)), None);
    }
}

#[cfg(test)]
mod entry_tests {
    use super::*;

    /// An index entry is ordered, equal and written as the list it stands for,
    /// for one value, several and none, of every kind.
    #[test]
    fn an_entry_is_the_list_it_stands_for() {
        let kinds = [Value::Null, Value::Int(-3), Value::Int(0), Value::Int(i64::MAX), Value::Dec { v: 5, s: 1 }, Value::Dec { v: -30, s: 1 }, Value::Double(0.5), Value::Double(-3.0), Value::Bool(false), Value::Bool(true), Value::Text("".into()), Value::Text("Ab".into()), Value::Text("ab".into()), Value::Text("7".into()), Value::Date(0), Value::Date(20000), Value::Ts(0), Value::Ts(-1), Value::Json("{}".into())];
        let one: Vec<OrdVal> = kinds.iter().cloned().map(OrdVal).collect();
        let mut lists: Vec<Vec<OrdVal>> = vec![vec![]];
        lists.extend(one.iter().map(|v| vec![v.clone()]));
        for a in &one {
            lists.extend(one.iter().map(|b| vec![a.clone(), b.clone()]));
        }
        lists.push(vec![one[1].clone(), one[2].clone(), one[3].clone()]);
        for a in &lists {
            let e = Entry::from(a.clone());
            assert!(matches!(e, Entry::One(_)) == (a.len() == 1) && *e == a[..] && *a.iter().cloned().collect::<Entry>() == a[..]);
            let (mut w, mut v) = (Writer(Vec::new()), Writer(Vec::new()));
            e.put(&mut w);
            a.put(&mut v);
            assert_eq!(w.0, v.0, "{a:?}");
            let mut r = Reader { b: &w.0, at: 0 };
            let back = Entry::take(&mut r).unwrap();
            assert!(format!("{back:?}") == format!("{a:?}") && r.at == w.0.len());
            assert!((0..w.0.len()).all(|n| Entry::take(&mut Reader { b: &w.0[..n], at: 0 }).is_none()), "cut short: {a:?}");
            for b in &lists {
                let f = Entry::from(b.clone());
                assert_eq!((e.cmp(&f), e == f), (a.cmp(b), a == b), "{a:?} and {b:?}");
            }
        }
        // The short way for two whole numbers is the order `sort_order` gives.
        for a in &kinds {
            for b in &kinds {
                assert_eq!(OrdVal(a.clone()).cmp(&OrdVal(b.clone())), crate::types::sort_order(a, b), "{a:?} and {b:?}");
            }
        }
    }
}
