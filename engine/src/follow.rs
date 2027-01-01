//! A second server that follows the first.
//!
//! The first reads the transactions that are safe in its log, from any place
//! in it, with no lock of the database (`Feed`). The second applies each to a
//! database of its own and writes it to a log of its own (`Db::take_sent`). Both
//! logs then have the same hash after the same number of transactions, and
//! that is what says where a follower is, and that it follows this log.

use crate::log::{frame_hash, header, lengths, Hash, LogError, Mark};
use crate::parts;
use std::io;
use std::path::PathBuf;

/// A log's bytes, from the first on, as they become safe.
pub trait Tail: Send {
    /// The next bytes, about `most` at a time, up to byte `upto` of the log's
    /// files. None at all: all up to there were given.
    fn more(&mut self, upto: u64, most: u64) -> io::Result<Vec<u8>>;
    /// How far it was read, in bytes of the log's files.
    fn at(&self) -> u64;
}

/// The files of a log, whichever part a byte is in.
pub struct Files {
    pub path: PathBuf,
    pub at: u64,
}

impl Tail for Files {
    fn at(&self) -> u64 {
        self.at
    }
    fn more(&mut self, upto: u64, most: u64) -> io::Result<Vec<u8>> {
        if self.at >= upto {
            return Ok(Vec::new());
        }
        // Opened each time: the log may have been cut since.
        let want = most.min(upto - self.at);
        let got = parts::Reader::open(&self.path)?.read(self.at, want)?;
        if got.len() as u64 != want {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("the log has {} bytes at {} where {want} are safe", got.len(), self.at)));
        }
        self.at += want;
        Ok(got)
    }
}

/// The transactions of a log, one after another, once they are safe.
pub struct Feed {
    tail: Box<dyn Tail>,
    /// Read and not yet given: from the start of a frame, or of the log's header.
    held: Vec<u8>,
    begun: bool,
    /// Where its first transaction starts in what is read first, and what must
    /// be right before it: the log's header, or the hash of the one before.
    skip: usize,
    before: Vec<u8>,
    /// How many were given, and the hash after the last.
    entries: u64,
    head: Hash,
}

const PIECE: u64 = 1 << 20;

impl Feed {
    pub fn new(tail: Box<dyn Tail>) -> Feed {
        Feed { tail, held: Vec::new(), begun: false, skip: header().len(), before: header(), entries: 0, head: crate::sha256::sha256(&header()) }
    }

    /// From the place `m` on, whose first transaction is `skip` bytes into the tail.
    pub(crate) fn after(tail: Box<dyn Tail>, m: &Mark, skip: u64) -> Feed {
        Feed { tail, held: Vec::new(), begun: false, skip: skip as usize, before: m.head.to_vec(), entries: m.entries, head: m.head }
    }

    /// Where it is: how many transactions were given, and the hash after the last.
    pub fn at(&self) -> (u64, Hash) {
        (self.entries, self.head)
    }

    /// How many bytes of the log's files up to `upto` are still to be read.
    pub fn left(&self, upto: u64) -> u64 {
        upto.saturating_sub(self.tail.at())
    }

    /// The next transactions safe by byte `upto`: at least one if there is
    /// one, and no more than `count` or, about, `most` bytes.
    pub fn next(&mut self, upto: u64, count: u64, most: usize) -> Result<Vec<Vec<u8>>, LogError> {
        let (mut out, mut size) = (Vec::new(), 0);
        loop {
            let mut at = 0;
            if !self.begun && self.held.len() >= self.skip {
                at = self.skip;
                if !self.held[..at].ends_with(&self.before) {
                    return Err(LogError::NotALog);
                }
                self.begun = true;
            }
            while self.begun && (out.len() as u64) < count && size < most {
                let rest = &self.held[at..];
                if rest.len() < 8 {
                    break;
                }
                let damaged = || LogError::Io(io::Error::new(io::ErrorKind::InvalidData, format!("transaction {} of the log is damaged", self.entries + 1)));
                let (n, _) = lengths(rest).ok_or_else(damaged)?;
                let Some(frame) = rest.get(..8 + n + 32) else { break };
                let body = &frame[8..8 + n];
                let hash = frame_hash(&self.head, body);
                if hash[..] != frame[8 + n..] {
                    return Err(damaged());
                }
                out.push(body.to_vec());
                size += n;
                at += frame.len();
                self.head = hash;
                self.entries += 1;
            }
            self.held.drain(..at);
            if out.len() as u64 >= count || size >= most {
                return Ok(out);
            }
            let more = self.tail.more(upto, PIECE)?;
            if more.is_empty() {
                return Ok(out);
            }
            self.held.extend(more);
        }
    }

    /// Go on to where a follower says it is. False if this log was never
    /// there: another database's, or one that went another way since.
    pub fn go_to(&mut self, upto: u64, entries: u64, head: &Hash) -> Result<bool, LogError> {
        while self.entries < entries {
            if self.next(upto, entries - self.entries, PIECE as usize)?.is_empty() {
                return Ok(false);
            }
        }
        Ok(self.entries == entries && self.head == *head)
    }
}

/// The hash after some more transactions.
pub fn head_after(head: &Hash, bodies: &[Vec<u8>]) -> Hash {
    bodies.iter().fold(*head, |h, b| frame_hash(&h, b))
}
