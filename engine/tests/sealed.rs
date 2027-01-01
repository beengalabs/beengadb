//! The encrypted log and signed heads (feature `crypto`). The same crash,
//! damage and failing-disk tests as the plain log in tests/log.rs, run
//! through the encryption.
#![cfg(feature = "crypto")]

use beenga_engine::log::{heads, Log, Medium};
use beenga_engine::sealed::{Keys, Sealed, HEADER_LEN, MAGIC};
use beenga_engine::signed::{contradiction, extends, verify_chain, Head, SignError, Signer};
use beenga_engine::{Db, Mem, Output, Value};
use std::io;
use std::sync::{Arc, Mutex};

/// A medium the test can still look at after the database takes it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Mem>>);
impl Medium for Shared {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.0.lock().unwrap().read_all()
    }
    fn append(&mut self, b: &[u8]) -> io::Result<()> {
        self.0.lock().unwrap().append(b)
    }
    fn truncate(&mut self, n: u64) -> io::Result<()> {
        self.0.lock().unwrap().truncate(n)
    }
}

fn count(db: &mut Db) -> i64 {
    match db.execute("SELECT COUNT(*) FROM t").unwrap() {
        Output::Rows { rows, .. } => match rows[0][0] {
            Value::Int(n) => n,
            _ => panic!(),
        },
        _ => panic!(),
    }
}

/// A sealed log of one table and `n` single-row inserts. Returns the bytes on
/// disk and, for each prefix of whole records, its length on disk.
fn build(keys: &Keys, n: usize) -> (Vec<u8>, Vec<usize>) {
    let disk = Shared::default();
    let sealed = Sealed::create(disk.clone(), &keys.public()).unwrap();
    let (mut db, _) = Db::open_on(Box::new(sealed)).unwrap();
    let mut ends = vec![disk.0.lock().unwrap().bytes.len()]; // the plain log's header is record 0
    db.execute("CREATE TABLE t (note VARCHAR(40))").unwrap();
    ends.push(disk.0.lock().unwrap().bytes.len());
    for i in 0..n {
        db.execute(&format!("INSERT INTO t (note) VALUES ('secret note {i}')")).unwrap();
        ends.push(disk.0.lock().unwrap().bytes.len());
    }
    let bytes = disk.0.lock().unwrap().bytes.clone();
    (bytes, ends)
}

fn open(keys: &Keys, bytes: &[u8]) -> Result<(Db, Vec<u8>), String> {
    let disk = Shared(Arc::new(Mutex::new(Mem { bytes: bytes.to_vec(), ..Default::default() })));
    let sealed = Sealed::open(disk.clone(), keys).map_err(|e| e.to_string())?;
    let (db, _) = Db::open_on(Box::new(sealed)).map_err(|e| e.to_string())?;
    let after = disk.0.lock().unwrap().bytes.clone();
    Ok((db, after))
}

#[test]
fn nothing_readable_on_disk() {
    let keys = Keys::generate().unwrap();
    let (bytes, _) = build(&keys, 5);
    assert!(bytes.starts_with(MAGIC));
    for needle in [&b"secret note"[..], b"CREATE", b"note", b"BEENGAE1"] {
        assert!(!bytes.windows(needle.len()).any(|w| w == needle), "{:?} is readable on disk", String::from_utf8_lossy(needle));
    }
    // The same work on a plain log does show it: the search can see.
    let (mut plain, _) = Db::open_on(Box::new(Mem::default())).unwrap();
    plain.execute("CREATE TABLE t (note VARCHAR(40))").unwrap();
    plain.execute("INSERT INTO t (note) VALUES ('secret note 0')").unwrap();
    let mut m = plain.into_medium().unwrap();
    let pb = m.read_all().unwrap();
    assert!(pb.windows(11).any(|w| w == b"secret note"));
}

#[test]
fn a_crash_at_every_byte() {
    let keys = Keys::generate().unwrap();
    let (bytes, ends) = build(&keys, 8);
    let mut cuts = 0;
    for cut in HEADER_LEN..=bytes.len() {
        let whole = ends.iter().filter(|e| **e <= cut).count(); // records that fit
        let (mut db, after) = open(&keys, &bytes[..cut]).unwrap_or_else(|e| panic!("cut at {cut}: {e}"));
        // Record 0 is the plain log's header, record 1 the CREATE TABLE.
        if whole >= 2 {
            assert_eq!(count(&mut db), whole as i64 - 2, "cut at {cut}");
            assert_eq!(after.len(), ends[whole - 1], "cut at {cut}: the unfinished record is cut off");
        }
        // It takes and keeps a new change.
        if whole >= 2 {
            db.execute("INSERT INTO t (note) VALUES ('after')").unwrap();
            let mut m = db.into_medium().unwrap();
            let _ = m.read_all();
        }
        cuts += 1;
    }
    // A crash while the file was being made: the header cut short counts as
    // an empty file, and a new one is made in its place.
    for cut in 0..HEADER_LEN {
        let disk = Shared(Arc::new(Mutex::new(Mem { bytes: bytes[..cut].to_vec(), ..Default::default() })));
        let sealed = Sealed::open_or_create(disk.clone(), &keys).unwrap_or_else(|e| panic!("header cut at {cut}: {e}"));
        let (mut db, _) = Db::open_on(Box::new(sealed)).unwrap();
        db.execute("CREATE TABLE t (note VARCHAR(40))").unwrap();
        assert_eq!(count(&mut db), 0);
        cuts += 1;
    }
    // But a whole header is never thrown away: one for other keys is refused.
    assert!(Sealed::open_or_create(Mem { bytes: bytes[..HEADER_LEN].to_vec(), ..Default::default() }, &Keys::generate().unwrap()).is_err());
    println!("sealed crash test: {cuts} cut points of a {}-byte file", bytes.len());
}

#[test]
fn damage_anywhere_is_refused_or_an_unfinished_last_write() {
    let keys = Keys::generate().unwrap();
    let (bytes, ends) = build(&keys, 6);
    let last_start = ends[ends.len() - 2];
    let (mut refused, mut unfinished) = (0, 0);
    for at in 0..bytes.len() {
        for flip in [0x01u8, 0x80, 0xff] {
            let mut b = bytes.clone();
            b[at] ^= flip;
            match open(&keys, &b) {
                Err(_) => refused += 1,
                Ok((mut db, after)) => {
                    // Only damage inside the last record may read as an unfinished write, losing that record alone.
                    assert!(at >= last_start, "a flip at byte {at} (of {}) was taken without complaint", bytes.len());
                    assert_eq!(count(&mut db), 5, "flip at {at}");
                    assert_eq!(after.len(), last_start);
                    unfinished += 1;
                }
            }
        }
    }
    println!("sealed damage test: {} flips, {refused} refused, {unfinished} read as an unfinished last write", bytes.len() * 3);
    assert!(refused > 0 && unfinished < 3 * (bytes.len() - last_start) + 1);
}

#[test]
fn records_moved_dropped_or_swapped_are_refused() {
    let keys = Keys::generate().unwrap();
    let (bytes, ends) = build(&keys, 4);
    let rec = |i: usize| bytes[ends[i]..ends[i + 1]].to_vec();
    // Record 0 is the plain log header: ends[0] is where record 1 starts. Rebuild from pieces.
    let first = bytes[HEADER_LEN..ends[0]].to_vec();
    let join = |order: &[Vec<u8>]| [&bytes[..HEADER_LEN], &order.concat()[..]].concat();
    let (r1, r2, r3, r4) = (rec(0), rec(1), rec(2), rec(3));
    assert!(open(&keys, &join(&[first.clone(), r1.clone(), r2.clone(), r3.clone(), r4.clone()])).is_ok(), "the pieces put back in order open");
    assert!(open(&keys, &join(&[first.clone(), r2.clone(), r1.clone(), r3.clone()])).is_err(), "two records swapped");
    assert!(open(&keys, &join(&[first.clone(), r1.clone(), r3.clone(), r4.clone()])).is_err(), "a record dropped from the middle");
    assert!(open(&keys, &join(&[first.clone(), r1.clone(), r1.clone()])).is_err(), "a record repeated");
    // A record from another file sealed for the same keys doesn't open here: each file has its own data key.
    let (other, oends) = build(&keys, 4);
    let foreign = other[oends[2]..oends[3]].to_vec();
    assert!(open(&keys, &join(&[first, r1, r2, foreign, r4])).is_err(), "a record from another file");
}

#[test]
fn wrong_keys_and_wrong_kinds_of_file() {
    let keys = Keys::generate().unwrap();
    let (bytes, _) = build(&keys, 2);
    let other = Keys::generate().unwrap();
    let err = open(&other, &bytes).err().unwrap();
    assert!(err.contains("other keys"), "{err}");
    // A plain log isn't opened as sealed, and a sealed file isn't read as a plain log.
    let (mut plain, _) = Db::open_on(Box::new(Mem::default())).unwrap();
    plain.execute("CREATE TABLE t (x INT)").unwrap();
    let pb = plain.into_medium().unwrap().read_all().unwrap();
    assert!(open(&keys, &pb).is_err());
    assert!(Db::open_on(Box::new(Mem { bytes: bytes.clone(), ..Default::default() })).is_err());
    // Making a sealed file over one that isn't empty is refused.
    assert!(Sealed::create(Mem { bytes: pb, ..Default::default() }, &keys.public()).is_err());
}

#[test]
fn a_disk_that_fails_part_way_through_a_write() {
    let keys = Keys::generate().unwrap();
    for fail_truncate in [false, true] {
        let probe = build(&keys, 1);
        let record_len = probe.1[2] - probe.1[1];
        for after in 0..record_len + 1 {
            let disk = Shared::default();
            let sealed = Sealed::create(disk.clone(), &keys.public()).unwrap();
            let (mut db, _) = Db::open_on(Box::new(sealed)).unwrap();
            db.execute("CREATE TABLE t (note VARCHAR(40))").unwrap();
            {
                let mut m = disk.0.lock().unwrap();
                m.fail_append_after = Some(after);
                m.fail_truncate = fail_truncate;
            }
            let told_ok = db.execute("INSERT INTO t (note) VALUES ('secret note 0')").is_ok();
            disk.0.lock().unwrap().fail_truncate = false;
            let bytes = disk.0.lock().unwrap().bytes.clone();
            let (mut again, _) = open(&keys, &bytes).unwrap_or_else(|e| panic!("after {after}, take-back fails {fail_truncate}: {e}"));
            let n = count(&mut again);
            // The one exception, as with the plain log: every byte written, the
            // disk says it failed, and the take-back fails too.
            let all_written = after >= record_len;
            assert!(n == told_ok as i64 || (all_written && fail_truncate && n == 1), "after {after} bytes, take-back fails {fail_truncate}: told ok {told_ok}, found {n}");
        }
    }
}

#[test]
fn key_files() {
    let keys = Keys::generate().unwrap();
    let back = Keys::from_bytes(&keys.to_bytes()).unwrap();
    assert_eq!(back.public().id(), keys.public().id());
    let (bytes, _) = build(&keys, 1);
    assert!(open(&back, &bytes).is_ok(), "keys read back from bytes open the file");
    // Halves of two different keys don't make one.
    let other = Keys::generate().unwrap().to_bytes();
    let mut mixed = keys.to_bytes();
    let ek_end = 8 + 32 + beenga_engine::sealed::MLKEM_EK_LEN;
    mixed[ek_end..].copy_from_slice(&other[ek_end..]);
    assert!(Keys::from_bytes(&mixed).is_err());
    assert!(Keys::from_bytes(b"BEENGAK1short").is_err());
    assert!(Keys::from_bytes(&keys.to_bytes()[1..]).is_err());
    // On disk: made owner-only, never over an existing file, refused when others can read it.
    let dir = std::env::temp_dir().join(format!("beenga-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("k.key");
    let _ = std::fs::remove_file(&f);
    Keys::make_file(&f).unwrap();
    assert!(Keys::make_file(&f).is_err(), "won't replace a key file");
    assert!(Keys::read_file(&f).is_ok());
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(Keys::read_file(&f).is_err(), "group-readable key file refused");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sha256_from_the_library_matches_our_own() {
    let mut x: u64 = 0x9e3779b97f4a7c15;
    for len in 0..700 {
        let data: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        assert_eq!(beenga_engine::sha256::sha256(&data), beenga_engine::sha256::own(&data), "length {len}");
    }
}

#[test]
fn signed_heads() {
    let keys = Keys::generate().unwrap();
    let (bytes, _) = build(&keys, 3);
    let disk = Mem { bytes, ..Default::default() };
    let (_, bodies, _) = Log::open(Sealed::open(disk, &keys).unwrap()).unwrap();
    let hs = heads(&bodies);
    let mut s = Signer::generate().unwrap();
    let h2 = Head { entries: 2, hash: hs[2] };
    let h4 = Head { entries: 4, hash: hs[4] };
    let a = s.sign(&h2);
    let b = s.sign(&h4);
    assert_eq!(verify_chain(s.public(), &[a.clone(), b.clone()]), Ok(Some(h4)));
    assert!(extends(&bodies, &h2) && extends(&bodies, &h4));
    assert!(!extends(&bodies, &Head { entries: 5, hash: hs[4] }), "past the end");
    assert!(!extends(&bodies, &Head { entries: 3, hash: hs[2] }), "wrong hash for the count");
    // A changed history doesn't pass through the old head.
    let mut changed = bodies.clone();
    changed[1][3] ^= 1;
    assert!(!extends(&changed, &h2));
    // Tampering, another key, out of order, two stories.
    let mut t = a.to_bytes();
    let n = t.len();
    t[40] ^= 1;
    assert!(matches!(beenga_engine::signed::SignedHead::from_bytes(&t).unwrap().check(s.public()), Err(SignError::BadSignature { .. })));
    t[40] ^= 1;
    t[n - 1] ^= 1;
    assert!(beenga_engine::signed::SignedHead::from_bytes(&t).unwrap().check(s.public()).is_err());
    let other = Signer::generate().unwrap();
    assert!(matches!(a.check(other.public()), Err(SignError::OtherKey { .. })));
    assert!(matches!(verify_chain(s.public(), &[b.clone(), a.clone()]), Err(SignError::OutOfOrder { .. })));
    let lie = s.sign(&Head { entries: 2, hash: hs[3] });
    assert!(contradiction(s.public(), &a, &lie));
    assert!(matches!(verify_chain(s.public(), &[a, b, lie]), Err(SignError::WentBackwards { .. })));
}
