//! Signed heads with ML-DSA-65 (FIPS 204), from aws-lc-rs. Built with the
//! `crypto` feature.
//!
//! A hash chain shows that history wasn't altered since a head someone kept.
//! A signature on the head shows who vouched for it. ML-DSA is built to
//! stand up to a quantum computer, and unlike the hash-based one-time scheme
//! a key may sign any number of times: losing count can't give the key away.
//!
//! What is signed, and stored, for each head:
//!
//!   magic (8) | method (1) | key id (8) | number (8) | changes (8) | head hash (32) | signature
//!
//! The signature covers everything before it. The number counts the
//! operator's signed heads, 0, 1, 2, ..., so a missing one shows.
//!
//! Two heads signed by one key that give different hashes for the same
//! number of changes are proof that the operator told two stories, whatever
//! their numbers. `contradiction` checks such a pair.

use crate::log::Hash;
use crate::sha256::sha256;
use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING};
use std::io;

const MAGIC: &[u8; 8] = b"BEENGAS2";
const SEED_MAGIC: &[u8; 8] = b"BEENGAD1";
/// ML-DSA-65. Recorded in every signed head so the method can be replaced later.
pub const METHOD_ML_DSA_65: u8 = 1;
const SIGNED_PART: usize = 8 + 1 + 8 + 8 + 8 + 32;
/// ML-DSA-65's signature and public key (FIPS 204, table 2).
pub const SIGNATURE_LEN: usize = 3309;
pub const PUBLIC_KEY_LEN: usize = 1952;
/// Bytes of a signed head.
pub const SIGNED_HEAD_LEN: usize = SIGNED_PART + SIGNATURE_LEN;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignError {
    /// Not the right length or form to be a signed head.
    Malformed,
    /// Signed with a method this build doesn't know.
    UnknownMethod(u8),
    /// Signed by another key.
    OtherKey { number: u64 },
    /// The signature doesn't check: the head or the signature was changed.
    BadSignature { number: u64 },
    /// A signed head is missing, repeated or out of place.
    OutOfOrder { expected: u64, found: u64 },
    /// A later signed head covers fewer changes than an earlier one.
    WentBackwards { number: u64 },
    /// Two signed heads give different hashes for the same number of changes.
    Contradiction { number: u64 },
}

/// Where a log stood: how many transactions, and the hash that ends the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub entries: u64,
    pub hash: Hash,
}

/// Whether a log with these transaction bodies (as `Log::open` returns them)
/// passed through `head`: it has at least that many transactions, and its
/// chain had that hash after them.
pub fn extends(bodies: &[Vec<u8>], head: &Head) -> bool {
    let all = crate::log::heads(bodies);
    all.get(head.entries as usize) == Some(&head.hash)
}

/// The operator's public key: what anyone checks signed heads against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey(Vec<u8>);

impl PublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<PublicKey, SignError> {
        if bytes.len() != PUBLIC_KEY_LEN {
            return Err(SignError::Malformed);
        }
        Ok(PublicKey(bytes.to_vec()))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    /// Eight bytes that name the key, carried in each signed head.
    pub fn id(&self) -> [u8; 8] {
        sha256(&self.0)[..8].try_into().expect("eight bytes")
    }
}

/// A head with the operator's signature on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedHead {
    pub number: u64,
    pub head: Head,
    key_id: [u8; 8],
    method: u8,
    signature: Vec<u8>,
}

impl SignedHead {
    /// The bytes the signature covers.
    pub fn message(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SIGNED_PART);
        out.extend_from_slice(MAGIC);
        out.push(self.method);
        out.extend_from_slice(&self.key_id);
        out.extend_from_slice(&self.number.to_le_bytes());
        out.extend_from_slice(&self.head.entries.to_le_bytes());
        out.extend_from_slice(&self.head.hash);
        out
    }

    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.message();
        out.extend_from_slice(&self.signature);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<SignedHead, SignError> {
        if bytes.len() < SIGNED_PART || &bytes[..8] != MAGIC {
            return Err(SignError::Malformed);
        }
        let method = bytes[8];
        if method != METHOD_ML_DSA_65 {
            return Err(SignError::UnknownMethod(method));
        }
        if bytes.len() != SIGNED_HEAD_LEN {
            return Err(SignError::Malformed);
        }
        let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
        Ok(SignedHead {
            method,
            key_id: bytes[9..17].try_into().expect("8 bytes"),
            number: u64_at(17),
            head: Head { entries: u64_at(25), hash: bytes[33..65].try_into().expect("32 bytes") },
            signature: bytes[SIGNED_PART..].to_vec(),
        })
    }

    /// Whether `key` signed exactly this.
    pub fn check(&self, key: &PublicKey) -> Result<(), SignError> {
        if self.method != METHOD_ML_DSA_65 {
            return Err(SignError::UnknownMethod(self.method));
        }
        if self.key_id != key.id() {
            return Err(SignError::OtherKey { number: self.number });
        }
        UnparsedPublicKey::new(&ML_DSA_65, key.as_bytes())
            .verify(&self.message(), &self.signature)
            .map_err(|_| SignError::BadSignature { number: self.number })
    }
}

/// Check a run of signed heads against the operator's key. They must be
/// numbered 0, 1, 2, ... with none missing, each signed by `key`, and never
/// go back on an earlier head. Returns the last head, or None for an empty run.
///
/// This says the operator vouched for these heads. Whether a given log
/// matches them is a separate check (`extends`).
pub fn verify_chain(key: &PublicKey, chain: &[SignedHead]) -> Result<Option<Head>, SignError> {
    let mut last: Option<Head> = None;
    for (n, signed) in chain.iter().enumerate() {
        if signed.number != n as u64 {
            return Err(SignError::OutOfOrder { expected: n as u64, found: signed.number });
        }
        signed.check(key)?;
        if let Some(prev) = last {
            if signed.head.entries < prev.entries {
                return Err(SignError::WentBackwards { number: signed.number });
            }
            if signed.head.entries == prev.entries && signed.head.hash != prev.hash {
                return Err(SignError::Contradiction { number: signed.number });
            }
        }
        last = Some(signed.head);
    }
    Ok(last)
}

/// Proof that the operator told two stories: both heads are signed by `key`
/// and give different hashes for the same number of changes. A head can't
/// have two histories, so one of them was made up.
pub fn contradiction(key: &PublicKey, a: &SignedHead, b: &SignedHead) -> bool {
    a.head.entries == b.head.entries && a.head.hash != b.head.hash && a.check(key).is_ok() && b.check(key).is_ok()
}

/// The operator's side: the private key, and a count of signed heads.
pub struct Signer {
    key: PqdsaKeyPair,
    public: PublicKey,
    next: u64,
}

impl Signer {
    pub fn generate() -> io::Result<Signer> {
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).map_err(|_| io::Error::other("ML-DSA key"))?;
        Ok(Signer::with(key, 0))
    }

    /// The key from its 32-byte seed (FIPS 204's ξ), carrying on from `next`.
    /// Unlike the one-time scheme, a `next` that is too low is harmless to the
    /// key: it only produces a number used twice, which `verify_chain` reports.
    pub fn from_seed(seed: &[u8], next: u64) -> io::Result<Signer> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("ML-DSA seed: {e}")))?;
        Ok(Signer::with(key, next))
    }

    fn with(key: PqdsaKeyPair, next: u64) -> Signer {
        let public = PublicKey(key.public_key().as_ref().to_vec());
        debug_assert_eq!(public.0.len(), PUBLIC_KEY_LEN);
        Signer { key, public, next }
    }

    pub fn seed(&self) -> Vec<u8> {
        self.key.seed().expect("a generated key keeps its seed").as_ref().to_vec()
    }

    pub fn public(&self) -> &PublicKey {
        &self.public
    }

    /// How many heads have been signed.
    pub fn used(&self) -> u64 {
        self.next
    }

    pub fn sign(&mut self, head: &Head) -> SignedHead {
        let mut signed = SignedHead { number: self.next, head: *head, key_id: self.public.id(), method: METHOD_ML_DSA_65, signature: Vec::new() };
        let mut sig = vec![0u8; SIGNATURE_LEN];
        let n = self.key.sign(&signed.message(), &mut sig).expect("ML-DSA signs");
        debug_assert_eq!(n, SIGNATURE_LEN);
        signed.signature = sig;
        self.next += 1;
        signed
    }

    /// Save the seed to a new file only its owner can read. Refuses to replace one.
    pub fn save_seed(&self, path: &std::path::Path) -> io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        f.write_all(&[SEED_MAGIC.as_slice(), &self.seed()].concat())?;
        f.sync_all()
    }

    pub fn load_seed(path: &std::path::Path, next: u64) -> io::Result<Signer> {
        let bytes = std::fs::read(path)?;
        let seed = bytes.strip_prefix(SEED_MAGIC).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not a BeengaDB signing key"))?;
        Signer::from_seed(seed, next)
    }
}
