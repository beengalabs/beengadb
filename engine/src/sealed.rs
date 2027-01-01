//! The log encrypted on disk. Built with the `crypto` feature (the server has
//! it), which brings in aws-lc-rs.
//!
//! `Sealed` wraps any `Medium`, so the log above it works as it does on a
//! plain file: it reads and writes plain bytes, and every check it makes (the
//! hash chain, torn writes, damage) still runs.
//!
//! On disk:
//!
//!   header | record | record | ...
//!
//! The header holds the data key, wrapped. A fresh 256-bit data key is made
//! for each file. It is wrapped with a hybrid of X25519 and ML-KEM-768: one
//! key exchange of each kind against the owner's public keys, both shared
//! secrets fed through HKDF-SHA256, and the result used to seal the data key
//! with AES-256-GCM. The file can be read only by whoever holds both private
//! keys, and stays safe while either exchange holds.
//!
//! Each record is one `append` from the log, which is one frame, sealed with
//! AES-256-GCM under the data key with a random 96-bit nonce. The record's
//! number is bound in as associated data, so a record moved, dropped or
//! swapped fails to open.
//!
//!   length (4) | length again, scrambled (4) | kind (1) | number (8) | nonce (12) | sealed bytes and tag
//!
//! What this doesn't do: hide how many records there are or how long each
//! is; keep the data key out of memory; let the key be changed without
//! writing the file again; protect a file whose key file sits beside it.

use crate::log::{sector_missing, Medium, JOINED};
use crate::follow::Tail;
use crate::sha256::sha256;
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::encoding::AsBigEndian;
use aws_lc_rs::hkdf::{Salt, HKDF_SHA256};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use std::io;
use std::sync::Arc;

/// Not the plain log's "BEENGAE1", so neither is read as the other.
pub const MAGIC: &[u8; 8] = b"BEENGAS1";
const KEY_MAGIC: &[u8; 8] = b"BEENGAK1";
/// Which key exchange wrapped the data key. Recorded so it can be replaced later.
const KEM_HYBRID_X25519_MLKEM768: u8 = 1;
/// Which cipher seals the records.
const AEAD_AES_256_GCM: u8 = 1;
const X_LEN: usize = 32;
const MLKEM_CT_LEN: usize = 1088;
/// ML-KEM-768's public key (FIPS 203, table 3). A test checks it against the library.
pub const MLKEM_EK_LEN: usize = 1184;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const KEY_LEN: usize = 32;
const WRAP_AT: usize = 8 + 1 + 1 + 8 + X_LEN + MLKEM_CT_LEN;
/// Bytes of the header.
pub const HEADER_LEN: usize = WRAP_AT + NONCE_LEN + KEY_LEN + TAG_LEN;
const LEN_SCRAMBLE: u32 = 0x5C3A_A53C;
/// Bytes a record adds to what it holds.
pub const RECORD_OVERHEAD: usize = 4 + 4 + 1 + 8 + NONCE_LEN + TAG_LEN;
const DATA: u8 = 1;

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}
fn crypto(what: &str) -> io::Error {
    io::Error::other(format!("cryptography failed: {what}"))
}

/// The owner's private keys: both halves of the hybrid.
pub struct Keys {
    x: PrivateKey,
    kem: DecapsulationKey,
    /// ML-KEM's public half. The library can't work it out again from the
    /// private key's bytes, so the key file keeps it too.
    kem_public: Vec<u8>,
}

/// The owner's public keys. Enough to make a sealed file, not to read one.
#[derive(Clone)]
pub struct PublicKeys {
    x: Vec<u8>,
    kem: Vec<u8>,
}

impl PublicKeys {
    /// Eight bytes that name this key pair, stored in each file's header so a
    /// wrong key is told apart from a damaged file.
    pub fn id(&self) -> [u8; 8] {
        let mut both = self.x.clone();
        both.extend(&self.kem);
        sha256(&both)[..8].try_into().expect("eight bytes")
    }
}

impl Keys {
    pub fn generate() -> io::Result<Keys> {
        let kem = DecapsulationKey::generate(&ML_KEM_768).map_err(|_| crypto("ML-KEM key"))?;
        let kem_public = kem.encapsulation_key().map_err(|_| crypto("ML-KEM public key"))?.key_bytes().map_err(|_| crypto("ML-KEM public key"))?.as_ref().to_vec();
        Ok(Keys { x: PrivateKey::generate(&X25519).map_err(|_| crypto("X25519 key"))?, kem, kem_public })
    }

    pub fn public(&self) -> PublicKeys {
        let x = self.x.compute_public_key().expect("a public key from a good private key");
        PublicKeys { x: x.as_ref().to_vec(), kem: self.kem_public.clone() }
    }

    /// The keys as bytes: magic, the X25519 seed, ML-KEM's public key, then its private key.
    pub fn to_bytes(&self) -> Vec<u8> {
        let seed: aws_lc_rs::encoding::Curve25519SeedBin = self.x.as_be_bytes().expect("an X25519 seed");
        let dk = self.kem.key_bytes().expect("ML-KEM key bytes");
        let mut out = KEY_MAGIC.to_vec();
        out.extend(seed.as_ref());
        out.extend(&self.kem_public);
        out.extend(dk.as_ref());
        out
    }

    /// Refuses a key whose two ML-KEM halves don't belong together: it
    /// seals a secret with the public half and opens it with the private one.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Keys> {
        let rest = bytes.strip_prefix(KEY_MAGIC).ok_or_else(|| bad("not a BeengaDB key file"))?;
        if rest.len() < X_LEN + MLKEM_EK_LEN {
            return Err(bad("key file too short"));
        }
        let (seed, rest) = rest.split_at(X_LEN);
        let (ek, dk) = rest.split_at(MLKEM_EK_LEN);
        let keys = Keys {
            x: PrivateKey::from_private_key(&X25519, seed).map_err(|_| bad("the X25519 key is unusable"))?,
            kem: DecapsulationKey::new(&ML_KEM_768, dk).map_err(|_| bad("the ML-KEM key is unusable"))?,
            kem_public: ek.to_vec(),
        };
        let (ct, sent) = EncapsulationKey::new(&ML_KEM_768, ek).map_err(|_| bad("the ML-KEM public key is unusable"))?.encapsulate().map_err(|_| crypto("ML-KEM"))?;
        let got = keys.kem.decapsulate(Ciphertext::from(ct.as_ref())).map_err(|_| crypto("ML-KEM"))?;
        if sent.as_ref() != got.as_ref() {
            return Err(bad("the key file's two ML-KEM halves don't belong together"));
        }
        Ok(keys)
    }

    /// Write new keys to a file only its owner can read. Refuses to replace a file.
    pub fn make_file(path: &std::path::Path) -> io::Result<Keys> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let keys = Keys::generate()?;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        f.write_all(&keys.to_bytes())?;
        f.sync_all()?;
        Ok(keys)
    }

    /// Read a key file, refusing one that others can read.
    pub fn read_file(path: &std::path::Path) -> io::Result<Keys> {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("others can read this key file (mode {:o}): chmod 600 it", mode & 0o777)));
        }
        Keys::from_bytes(&std::fs::read(path)?)
    }
}

/// The key that seals the data key: HKDF over both shared secrets and
/// everything the header says about how they were made.
fn wrap_key(ss_kem: &[u8], ss_x: &[u8], header_so_far: &[u8], public: &PublicKeys) -> io::Result<LessSafeKey> {
    let mut ikm = ss_kem.to_vec();
    ikm.extend(ss_x);
    let mut info = header_so_far.to_vec();
    info.extend(&public.x);
    info.extend(&public.kem);
    let info = [b"beenga data key wrap v1".as_slice(), &sha256(&info)];
    let prk = Salt::new(HKDF_SHA256, MAGIC).extract(&ikm);
    let okm = prk.expand(&info, &AES_256_GCM).map_err(|_| crypto("HKDF"))?;
    Ok(LessSafeKey::new(UnboundKey::from(okm)))
}

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    aws_lc_rs::rand::fill(&mut b).map_err(|_| crypto("random bytes"))?;
    Ok(b)
}

/// Whether these bytes start like a sealed file.
pub fn is_sealed(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// The data key from a file's header, using the owner's private keys.
pub(crate) fn unlock(bytes: &[u8], keys: &Keys) -> io::Result<LessSafeKey> {
    if bytes.len() < HEADER_LEN || !is_sealed(bytes) {
        return Err(bad("not a sealed BeengaDB file"));
    }
    if bytes[8] != KEM_HYBRID_X25519_MLKEM768 || bytes[9] != AEAD_AES_256_GCM {
        return Err(bad(format!("sealed with methods {} and {}, which this build doesn't know", bytes[8], bytes[9])));
    }
    let public = keys.public();
    if bytes[10..18] != public.id() {
        return Err(bad("this file was sealed for other keys"));
    }
    let header = &bytes[..WRAP_AT];
    let their_x = &bytes[18..18 + X_LEN];
    let ct = &bytes[18 + X_LEN..WRAP_AT];
    let ss_x = agreement::agree(&keys.x, UnparsedPublicKey::new(&X25519, their_x), crypto("X25519"), |k| Ok(k.to_vec()))?;
    let ss_kem = keys.kem.decapsulate(Ciphertext::from(ct)).map_err(|_| crypto("ML-KEM"))?;
    let wrap = wrap_key(ss_kem.as_ref(), &ss_x, header, &public)?;
    let nonce: [u8; NONCE_LEN] = bytes[WRAP_AT..WRAP_AT + NONCE_LEN].try_into().expect("twelve bytes");
    let mut sealed_key = bytes[WRAP_AT + NONCE_LEN..HEADER_LEN].to_vec();
    let data_key = wrap
        .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(header), &mut sealed_key)
        .map_err(|_| bad("the data key doesn't open: the header is damaged"))?;
    Ok(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, data_key).map_err(|_| crypto("data key"))?))
}

/// A medium whose bytes are encrypted on the one below it.
pub struct Sealed<M: Medium> {
    inner: M,
    key: Arc<LessSafeKey>,
    /// How many plain bytes the log above has written.
    plain_len: u64,
    /// The number the next record gets.
    next: u64,
    /// The last record: where its plain bytes start, and where it sits on disk.
    last: Option<(u64, u64)>,
    disk_len: u64,
    /// The plain bytes read when the file was opened, from the plain byte
    /// given, until the log above takes them. Not kept after that.
    pending: Option<(u64, Vec<u8>)>,
    /// Random bytes for the appends that follow at once (`expect`), each
    /// taken off as it is used. Asking for a few costs as much as for all
    /// (about 6 microseconds), and commits wait for it one after another.
    nonces: Vec<[u8; NONCE_LEN]>,
}

fn aad(kind: u8, number: u64) -> [u8; 17] {
    let mut a = [0u8; 17];
    a[..8].copy_from_slice(b"BEENGAr1");
    a[8] = kind;
    a[9..].copy_from_slice(&number.to_le_bytes());
    a
}

impl<M: Medium> Sealed<M> {
    /// Start a new sealed file on an empty medium. Needs the public keys only.
    pub fn create(mut inner: M, public: &PublicKeys) -> io::Result<Sealed<M>> {
        if !inner.read_part(0, 1)?.is_empty() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the medium isn't empty"));
        }
        let (header, key) = new_data_key(public)?;
        inner.append(&header)?;
        Ok(Sealed::fresh(inner, key))
    }

    fn fresh(inner: M, key: LessSafeKey) -> Sealed<M> {
        Sealed { inner, key: Arc::new(key), plain_len: 0, next: 0, last: None, disk_len: HEADER_LEN as u64, pending: None, nonces: Vec::new() }
    }
}

/// A fresh data key, and the header that holds it wrapped for the owner's
/// public keys. A sealed log and a sealed page file start with one.
pub(crate) fn new_data_key(public: &PublicKeys) -> io::Result<(Vec<u8>, LessSafeKey)> {
    {
        let data_key: [u8; KEY_LEN] = random()?;
        let mine = PrivateKey::generate(&X25519).map_err(|_| crypto("X25519 key"))?;
        let mine_public = mine.compute_public_key().map_err(|_| crypto("X25519 public key"))?;
        let ss_x = agreement::agree(&mine, UnparsedPublicKey::new(&X25519, &public.x), crypto("X25519"), |k| Ok(k.to_vec()))?;
        let ek = EncapsulationKey::new(&ML_KEM_768, &public.kem).map_err(|_| bad("the ML-KEM public key is unusable"))?;
        let (ct, ss_kem) = ek.encapsulate().map_err(|_| crypto("ML-KEM"))?;
        let mut header = MAGIC.to_vec();
        header.push(KEM_HYBRID_X25519_MLKEM768);
        header.push(AEAD_AES_256_GCM);
        header.extend(public.id());
        header.extend(mine_public.as_ref());
        header.extend(ct.as_ref());
        debug_assert_eq!(header.len(), WRAP_AT);
        let wrap = wrap_key(ss_kem.as_ref(), &ss_x, &header, public)?;
        let nonce: [u8; NONCE_LEN] = random()?;
        let mut sealed_key = data_key.to_vec();
        wrap.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(&header[..]), &mut sealed_key).map_err(|_| crypto("sealing the data key"))?;
        header.extend(nonce);
        header.extend(sealed_key);
        debug_assert_eq!(header.len(), HEADER_LEN);
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &data_key).map_err(|_| crypto("data key"))?);
        Ok((header, key))
    }
}

impl<M: Medium> Sealed<M> {

    /// Open a sealed file. A record cut short at the very end (a crash in the
    /// middle of a write) is cut off the disk. A record that fails to open
    /// anywhere else is damage, and opening fails without changing the file.
    pub fn open(mut inner: M, keys: &Keys) -> io::Result<Sealed<M>> {
        let head = inner.read_part(0, HEADER_LEN)?;
        let key = unlock(&head, keys)?;
        let mut me = Sealed::fresh(inner, key);
        let plain = me.scan(0, 0, HEADER_LEN as u64)?;
        me.pending = Some((0, plain));
        Ok(me)
    }

    /// Open a sealed file from the record `Medium::mark` named, without
    /// reading what comes before it. Only the records from there on are
    /// checked.
    pub fn open_at(mut inner: M, keys: &Keys, hint: &[u8]) -> io::Result<Sealed<M>> {
        let head = inner.read_part(0, HEADER_LEN)?;
        let key = unlock(&head, keys)?;
        let mut me = Sealed::fresh(inner, key);
        let (number, start, disk) = read_hint(hint)?;
        let plain = me.scan(number, start, disk)?;
        me.pending = Some((start, plain));
        Ok(me)
    }

    /// Read and open every record from record `number`, which starts at
    /// plain byte `start` and disk byte `disk`, to the end. Sets where the
    /// file ends, and gives the plain bytes from `start`.
    fn scan(&mut self, number: u64, start: u64, disk: u64) -> io::Result<Vec<u8>> {
        if disk < HEADER_LEN as u64 {
            return Err(bad("a record can't start inside the header"));
        }
        let bytes = self.inner.read_part(disk, usize::MAX)?;
        let mut plain = Vec::new();
        let (mut at, mut n, mut last) = (0usize, number, None);
        let mut torn_at = None;
        while at < bytes.len() {
            match self.read_record(&bytes, at, disk)? {
                Some((got, content, len)) => {
                    if got != n {
                        return Err(bad(format!("record {got} found where record {n} should be")));
                    }
                    last = Some((start + plain.len() as u64, disk + at as u64));
                    plain.extend(content);
                    at += len;
                    n += 1;
                }
                None => {
                    torn_at = Some(at);
                    break;
                }
            }
        }
        if number > 0 && n == number {
            return Err(bad(format!("record {number} isn't in the file")));
        }
        self.next = n;
        self.last = last;
        self.plain_len = start + plain.len() as u64;
        self.disk_len = disk + at as u64;
        if let Some(cut) = torn_at {
            self.inner.truncate(disk + cut as u64)?;
        }
        Ok(plain)
    }

    /// Open a sealed file, or start one on an empty medium. A header cut
    /// short (a crash while the file was being made, before anything could
    /// be committed) counts as empty.
    pub fn open_or_create(mut inner: M, keys: &Keys) -> io::Result<Sealed<M>> {
        let bytes = inner.read_part(0, HEADER_LEN)?;
        let start = &bytes[..bytes.len().min(MAGIC.len())];
        if bytes.len() < HEADER_LEN && MAGIC.starts_with(start) {
            inner.truncate(0)?;
            return Sealed::create(inner, &keys.public());
        }
        Sealed::open(inner, keys)
    }

    /// One record at `at`: its number, content and length on disk. None for a
    /// record cut short at the end.
    fn read_record(&self, bytes: &[u8], at: usize, base: u64) -> io::Result<Option<(u64, Vec<u8>, usize)>> {
        let shown = base + at as u64;
        let rest = &bytes[at..];
        if rest.len() < 8 {
            return Ok(None); // a length cut short: the end of an unfinished write
        }
        let Some((len, _)) = lengths(rest) else {
            // A length written in part, then nothing or zeros (space the file
            // system set aside that the write never filled). Damage in the
            // middle of a file has records after it.
            let unfinished = rest[8..].iter().all(|b| *b == 0) || (sector_missing(bytes, at, at + 8, base) && !self.synced_after(bytes, at));
            return if unfinished { Ok(None) } else { Err(bad(format!("a record's length is damaged at byte {shown}"))) };
        };
        if len < RECORD_OVERHEAD {
            return Err(bad(format!("a record too short to be one at byte {shown}")));
        }
        if rest.len() < len {
            return Ok(None);
        }
        let (kind, number, opened) = self.unseal(&rest[..len]);
        match opened {
            Some(content) if kind == DATA => Ok(Some((number, content, len))),
            Some(_) => Err(bad(format!("a record of kind {kind}, which this build doesn't know, at byte {shown}"))),
            // A record that doesn't open is damage unless nothing but zeros
            // comes after it, which is what an append cut short leaves.
            None if bytes[at + len..].iter().all(|b| *b == 0) => Ok(None),
            // Or a sector of it was never written, and nothing after it was written later.
            None if sector_missing(bytes, at, at + len, base) && !self.synced_after(bytes, at) => Ok(None),
            None => Err(bad(format!("record {number} at byte {shown} doesn't open: the file is damaged"))),
        }
    }

    /// A whole record: its kind, its number, and what it holds if it opens.
    fn unseal(&self, record: &[u8]) -> (u8, u64, Option<Vec<u8>>) {
        unseal(&self.key, record)
    }

    /// Whether a record after byte `at` opens that was written once all before
    /// it was synced: then what is broken at `at` is damage (see log.rs).
    fn synced_after(&self, bytes: &[u8], at: usize) -> bool {
        let last = bytes.iter().rposition(|b| *b != 0).unwrap_or(0);
        (at + 1..last).any(|q| {
            let rest = &bytes[q..];
            rest.len() >= RECORD_OVERHEAD && matches!(lengths(rest), Some((len, false)) if (RECORD_OVERHEAD..=rest.len()).contains(&len) && self.unseal(&rest[..len]).2.is_some())
        })
    }

    fn seal(&mut self, number: u64, content: &[u8]) -> io::Result<Vec<u8>> {
        // Taken off: no two records ever get the same one.
        let nonce: [u8; NONCE_LEN] = self.nonces.pop().map_or_else(random, Ok)?;
        let len = (RECORD_OVERHEAD + content.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend(len.to_le_bytes());
        out.extend((len ^ LEN_SCRAMBLE).to_le_bytes());
        out.push(DATA);
        out.extend(number.to_le_bytes());
        out.extend(nonce);
        let at = out.len();
        out.extend(content);
        let tag = self.key.seal_in_place_separate_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad(DATA, number)), &mut out[at..]).map_err(|_| crypto("sealing a record"))?;
        out.extend(tag.as_ref());
        Ok(out)
    }

    /// The data key leaves with the medium. Nothing is written.
    pub fn into_inner(self) -> M {
        self.inner
    }
}

/// The length at the start of a record, and whether it was written with the one
/// before it. None if the two copies differ.
fn lengths(b: &[u8]) -> Option<(usize, bool)> {
    let a = u32::from_le_bytes(b[..4].try_into().expect("four"));
    let twice = u32::from_le_bytes(b[4..8].try_into().expect("four"));
    (a ^ LEN_SCRAMBLE == twice).then_some(((a & !JOINED) as usize, a & JOINED != 0))
}

fn read_hint(hint: &[u8]) -> io::Result<(u64, u64, u64)> {
    if hint.len() != 24 {
        return Err(bad("a mark of the wrong size for a sealed file"));
    }
    let n = |i: usize| u64::from_le_bytes(hint[i..i + 8].try_into().expect("eight"));
    Ok((n(0), n(8), n(16)))
}

fn unseal(key: &LessSafeKey, record: &[u8]) -> (u8, u64, Option<Vec<u8>>) {
    let (kind, number) = (record[8], u64::from_le_bytes(record[9..17].try_into().expect("eight")));
    let nonce: [u8; NONCE_LEN] = record[17..17 + NONCE_LEN].try_into().expect("twelve");
    let mut body = record[17 + NONCE_LEN..].to_vec();
    (kind, number, key.open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(aad(kind, number)), &mut body).ok().map(|p| p.to_vec()))
}

/// The plain bytes of a sealed log that is being written, for a follower.
struct Opened {
    inner: Box<dyn Tail>,
    key: Arc<LessSafeKey>,
    /// Read and not yet opened.
    held: Vec<u8>,
    past_header: bool,
    next: u64,
}

impl Tail for Opened {
    fn at(&self) -> u64 {
        self.inner.at()
    }
    fn more(&mut self, upto: u64, most: u64) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while out.is_empty() {
            let more = self.inner.more(upto, most)?;
            if more.is_empty() {
                break;
            }
            self.held.extend(more);
            let mut at = 0;
            if !self.past_header {
                if self.held.len() < HEADER_LEN {
                    continue;
                }
                (at, self.past_header) = (HEADER_LEN, true);
            }
            while let Some(rest) = self.held.get(at..).filter(|r| r.len() >= 8) {
                let damaged = || bad(format!("record {} of the log is damaged", self.next));
                let (len, _) = lengths(rest).filter(|(n, _)| *n >= RECORD_OVERHEAD).ok_or_else(damaged)?;
                let Some(record) = rest.get(..len) else { break };
                match unseal(&self.key, record) {
                    (DATA, n, Some(plain)) if n == self.next => out.extend(plain),
                    _ => return Err(damaged()),
                }
                self.next += 1;
                at += len;
            }
            self.held.drain(..at);
        }
        Ok(out)
    }
}

impl<M: Medium> Medium for Sealed<M> {
    fn tail_at(&self, _: u64, hint: &[u8]) -> Option<(Box<dyn Tail>, u64)> {
        let (next, start, disk) = if hint.is_empty() { (0, 0, 0) } else { read_hint(hint).ok()? };
        Some((Box::new(Opened { inner: self.inner.tail_at(disk, &[])?.0, key: self.key.clone(), held: Vec::new(), past_header: disk > 0, next }), start))
    }
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        match self.pending.take() {
            Some((0, plain)) => Ok(plain),
            _ => self.scan(0, 0, HEADER_LEN as u64),
        }
    }

    fn read_tail(&mut self, at: u64, hint: &[u8]) -> io::Result<Vec<u8>> {
        let (start, plain) = match self.pending.take() {
            Some((start, plain)) if start <= at => (start, plain),
            _ if !hint.is_empty() => {
                let (number, start, disk) = read_hint(hint)?;
                (start, self.scan(number, start, disk)?)
            }
            _ => (0, self.scan(0, 0, HEADER_LEN as u64)?),
        };
        let skip = ((at - start) as usize).min(plain.len());
        Ok(plain[skip..].to_vec())
    }

    /// The last record: its number, and where it starts in plain bytes and on disk.
    fn mark(&self) -> Vec<u8> {
        let (start, disk) = self.last.unwrap_or((0, HEADER_LEN as u64));
        let mut out = self.next.saturating_sub(1).to_le_bytes().to_vec();
        out.extend(start.to_le_bytes());
        out.extend(disk.to_le_bytes());
        out
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let number = self.next;
        let sealed = self.seal(number, bytes)?;
        let at = self.disk_len;
        if let Err(e) = self.inner.append(&sealed) {
            // Cut off whatever part of it reached the disk, so the next record
            // doesn't land after half of this one. If that fails too, opening
            // the file later finds the half record at the end and drops it.
            let _ = self.inner.truncate(at);
            return Err(e);
        }
        self.last = Some((self.plain_len, at));
        self.plain_len += bytes.len() as u64;
        self.next += 1;
        self.disk_len += sealed.len() as u64;
        Ok(())
    }
    fn expect(&mut self, appends: usize) -> io::Result<()> {
        self.nonces.clear();
        // One is as well drawn when it is needed.
        if appends > 1 {
            let mut all = vec![0u8; appends * NONCE_LEN];
            aws_lc_rs::rand::fill(&mut all).map_err(|_| crypto("random bytes"))?;
            self.nonces.extend(all.chunks_exact(NONCE_LEN).map(|c| <[u8; NONCE_LEN]>::try_from(c).expect("twelve")));
        }
        Ok(())
    }
    fn group(&mut self) -> Option<std::sync::Arc<crate::log::Group>> {
        self.inner.group()
    }
    fn handed(&self) -> Option<std::sync::Arc<crate::log::Group>> {
        self.inner.handed()
    }
    fn sync_now(&mut self) -> io::Result<()> {
        self.inner.sync_now()
    }
    fn part(&self) -> u64 {
        self.inner.part()
    }
    /// From the start of the last record: opening at a mark reads all of it.
    fn cut(&mut self, _from: u64, _first: usize) -> io::Result<bool> {
        match self.last {
            Some((_, disk)) => self.inner.cut(disk, HEADER_LEN),
            None => Ok(false),
        }
    }
    fn room(&self, n: usize) -> usize {
        self.inner.room(RECORD_OVERHEAD + n)
    }

    /// Only to the start of the last record: the log cuts back one frame.
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        if len >= self.plain_len {
            return if len == self.plain_len { Ok(()) } else { Err(io::Error::new(io::ErrorKind::InvalidInput, "can't grow a file by cutting it")) };
        }
        match self.last {
            Some((start, disk)) if start == len => {
                self.inner.truncate(disk)?;
                self.plain_len = len;
                self.next -= 1;
                self.disk_len = disk;
                self.last = None;
                Ok(())
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "a sealed file is cut back only to the start of its last record")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether or not it was told how many follow, and however many then do:
    /// every record has random bytes of its own, none is left from one round
    /// for the next, and the file opens to what was written.
    #[test]
    fn no_two_records_share_their_random_bytes() {
        let keys = Keys::generate().unwrap();
        let mut s = Sealed::create(crate::log::Mem::default(), &keys.public()).unwrap();
        let (mut plain, mut left) = (Vec::new(), std::collections::HashSet::new());
        for (told, come) in [(0, 2), (1, 1), (1, 3), (2, 2), (64, 64), (64, 10), (5, 5), (3, 7), (0, 1), (1000, 1000)] {
            s.expect(told).unwrap();
            assert_eq!(s.nonces.len(), if told > 1 { told } else { 0 });
            assert!(s.nonces.iter().all(|n| !left.contains(n)), "thrown away, and drawn again");
            for i in 0..come {
                let b = [i as u8; 21];
                s.append(&b).unwrap();
                plain.extend(b);
            }
            assert_eq!(s.nonces.len(), if told > 1 { told.saturating_sub(come) } else { 0 });
            left.extend(s.nonces.iter().copied());
        }
        let disk = s.into_inner();
        let (mut at, mut seen) = (HEADER_LEN, std::collections::HashSet::new());
        while at < disk.bytes.len() {
            let (len, _) = lengths(&disk.bytes[at..]).unwrap();
            assert!(seen.insert(disk.bytes[at + 17..at + 17 + NONCE_LEN].to_vec()), "used twice");
            at += len;
        }
        assert_eq!(seen.len(), 1095);
        assert_eq!(Sealed::open(disk, &keys).unwrap().read_all().unwrap(), plain);
    }

    /// The key that seals the data key changes if either shared secret does:
    /// the file stays safe while either key exchange holds.
    #[test]
    fn the_wrapping_key_needs_both_secrets() {
        let public = Keys::generate().unwrap().public();
        let (kem, x, header) = ([7u8; 32], [9u8; 32], b"header".to_vec());
        let sealed = |key: LessSafeKey| {
            let mut m = b"data key".to_vec();
            key.seal_in_place_append_tag(Nonce::assume_unique_for_key([0; NONCE_LEN]), Aad::empty(), &mut m).unwrap();
            m
        };
        let opens = |key: LessSafeKey, mut m: Vec<u8>| key.open_in_place(Nonce::assume_unique_for_key([0; NONCE_LEN]), Aad::empty(), &mut m).is_ok();
        let m = sealed(wrap_key(&kem, &x, &header, &public).unwrap());
        assert!(opens(wrap_key(&kem, &x, &header, &public).unwrap(), m.clone()));
        assert!(!opens(wrap_key(&[8u8; 32], &x, &header, &public).unwrap(), m.clone()), "another ML-KEM secret");
        assert!(!opens(wrap_key(&kem, &[8u8; 32], &header, &public).unwrap(), m.clone()), "another X25519 secret");
        assert!(!opens(wrap_key(&kem, &x, b"headex", &public).unwrap(), m), "another header");
    }

    #[test]
    fn sizes_match_the_standard() {
        let k = Keys::generate().unwrap();
        assert_eq!(k.public().kem.len(), MLKEM_EK_LEN, "FIPS 203 table 3");
        assert_eq!(k.public().x.len(), X_LEN);
    }
}
