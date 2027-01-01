//! Memory for small things (`src/alloc.rs`), used here for everything the
//! tests ask for, by their threads and the test runner's.

use beenga_engine::alloc::Small;
use std::alloc::{GlobalAlloc, Layout};
use std::sync::mpsc::channel;

#[global_allocator]
static MEMORY: Small = Small;

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
}

/// A piece asked for, filled with its own mark from end to end.
struct Piece {
    at: *mut u8,
    layout: Layout,
    mark: u8,
}
unsafe impl Send for Piece {}

impl Piece {
    fn new(r: &mut Rng) -> Piece {
        let size = if r.below(8) == 0 { 1 + r.below(5000) } else { 1 + r.below(600) };
        let layout = Layout::from_size_align(size, 1 << r.below(8)).unwrap();
        let mark = r.below(256) as u8;
        let at = unsafe {
            if r.below(4) == 0 {
                let p = MEMORY.alloc_zeroed(layout);
                assert!((0..size).all(|i| *p.add(i) == 0), "asked for zeros");
                p
            } else {
                MEMORY.alloc(layout)
            }
        };
        assert!(!at.is_null() && at as usize % layout.align() == 0, "{layout:?}");
        unsafe { at.write_bytes(mark, size) };
        Piece { at, layout, mark }
    }

    /// No one else wrote in it.
    fn whole(&self) {
        assert!((0..self.layout.size()).all(|i| unsafe { *self.at.add(i) } == self.mark), "someone else has part of {:?}", self.layout);
    }

    fn resize(&mut self, size: usize) {
        self.whole();
        let kept = size.min(self.layout.size());
        self.at = unsafe { MEMORY.realloc(self.at, self.layout, size) };
        self.layout = Layout::from_size_align(size, self.layout.align()).unwrap();
        assert!(self.at as usize % self.layout.align() == 0);
        assert!((0..kept).all(|i| unsafe { *self.at.add(i) } == self.mark), "what was in it went with it");
        unsafe { self.at.write_bytes(self.mark, size) };
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        self.whole();
        unsafe { MEMORY.dealloc(self.at, self.layout) };
    }
}

/// Threads ask, resize, give back and hand pieces to each other to give back,
/// ending and starting as they go. No piece is ever two threads' at once.
#[test]
fn no_piece_is_given_twice() {
    for round in 0..6u64 {
        let (to, from): (Vec<_>, Vec<_>) = (0..8).map(|_| channel::<Piece>()).unzip();
        std::thread::scope(|s| {
            for (t, mine) in from.into_iter().enumerate() {
                let to = to.clone();
                s.spawn(move || {
                    let mut r = Rng((round * 8 + t as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                    let mut held: Vec<Piece> = Vec::new();
                    for _ in 0..60_000 {
                        match r.below(10) {
                            0..=4 => held.push(Piece::new(&mut r)),
                            5 if !held.is_empty() => {
                                let i = r.below(held.len());
                                held[i].resize(1 + r.below(700));
                            }
                            6 | 7 if !held.is_empty() => {
                                let i = r.below(held.len());
                                let _ = to[r.below(8)].send(held.swap_remove(i));
                            }
                            _ => {
                                if let Ok(p) = mine.try_recv() {
                                    drop(p);
                                }
                                if !held.is_empty() {
                                    let i = r.below(held.len());
                                    held.swap_remove(i);
                                }
                            }
                        }
                        // In waves, so batches go back and forth.
                        if held.len() > 3000 {
                            held.truncate(100);
                        }
                    }
                });
            }
            drop(to);
        });
    }
}

/// How much of the system's memory this process has.
fn taken() -> u64 {
    let pid = std::process::id().to_string();
    let o = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid]).output().unwrap();
    String::from_utf8(o.stdout).unwrap().trim().parse::<u64>().unwrap() * 1024
}

/// Connections come and go, one thread each, and what is asked for on one
/// thread is given back on another: nothing is lost on the way. And after a
/// great many things at once are let go, new ones take no more than they did.
#[test]
fn what_threads_leave_is_used_again() {
    let wave = || {
        for _ in 0..50 {
            let hs: Vec<_> = (0..8).map(|n| std::thread::spawn(move || (0..2000).map(|i| vec![n as u8; 1 + i % 500]).collect::<Vec<_>>())).collect();
            for h in hs {
                drop(h.join().unwrap());
            }
        }
        let many: Vec<Vec<u8>> = (0..100_000).map(|i| vec![1; 1 + i % 500]).collect();
        drop(many);
    };
    wave();
    let before = taken();
    for _ in 0..10 {
        wave();
    }
    let after = taken();
    assert!(after < before + (64 << 20), "{} MB, then {} MB", before >> 20, after >> 20);
}

/// Something a thread keeps is let go as the thread ends, when the thread's
/// own lists may be gone already.
#[test]
fn a_thread_that_is_ending_may_still_ask_and_give_back() {
    struct Last(Vec<Vec<u8>>);
    impl Drop for Last {
        fn drop(&mut self) {
            let more: Vec<String> = (0..200).map(|i| "x".repeat(1 + i * 3)).collect();
            assert!(more.iter().enumerate().all(|(i, s)| s.len() == 1 + i * 3 && s.bytes().all(|b| b == b'x')));
            assert!(self.0.iter().enumerate().all(|(i, v)| v.iter().all(|b| *b == i as u8)));
        }
    }
    thread_local!(static KEPT: std::cell::RefCell<Option<Last>> = const { std::cell::RefCell::new(None) });
    for first in [true, false] {
        for _ in 0..200 {
            std::thread::spawn(move || {
                // Set up before or after the thread first asks for memory of its own.
                if first {
                    KEPT.with(|k| assert!(k.borrow().is_none()));
                }
                let v = (0..200usize).map(|i| vec![i as u8; 1 + i * 2]).collect();
                KEPT.with(|k| *k.borrow_mut() = Some(Last(v)));
            })
            .join()
            .unwrap();
        }
    }
}
