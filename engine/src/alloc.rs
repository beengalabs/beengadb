//! Memory for small things, kept a while by the thread that let it go.
//!
//! A statement asks for some dozens of small pieces of memory and gives them
//! back within microseconds, often on another thread than the one that asked.
//! Each thread keeps lists of free pieces by size, so asking and giving back
//! are a few instructions each and take no lock. A thread with too many of a
//! size hands a batch to the others; one with none takes a batch.
//!
//! - Every piece is the system's own, asked for one by one and given back to it
//!   the same way: this only stands in front.
//! - What is kept is bounded. A thread has at most two batches of each size,
//!   some 4 KB of each and 120 KB in all, and gives them back when it ends.
//!   All threads together put aside at most `ASIDE` batches of each size,
//!   some 4 MB in all. The rest goes back to the system.
//! - The server uses it (`beengad`). The library leaves the choice to whoever
//!   uses it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};

const STEP: usize = 16;
const LARGEST: usize = 512;
const SIZES: usize = LARGEST / STEP;
/// Batches of a size that no thread has, at most.
const ASIDE: u32 = 64;

/// Pieces of a size handed over at once: about 2 KB of them, from 4 to 32.
const fn batch(i: usize) -> u32 {
    let n = 2048 / ((i + 1) * STEP);
    if n > 32 {
        32
    } else if n < 4 {
        4
    } else {
        n as u32
    }
}

/// Memory for small pieces. See the top of this file.
pub struct Small;

/// A free piece: the next of its batch, and in a batch's first piece the next batch.
struct Free {
    next: *mut Free,
    batch: *mut Free,
}

#[derive(Clone, Copy)]
struct List {
    head: *mut Free,
    n: u32,
}

const NONE: List = List { head: null_mut(), n: 0 };

/// One thread's pieces of each size: a list, and a full batch put aside, so
/// that a thread asking and giving back around a batch's edge doesn't go to
/// the others each time.
struct Mine {
    lists: UnsafeCell<[(List, *mut Free); SIZES]>,
}

thread_local! {
    static MINE: Mine = const { Mine { lists: UnsafeCell::new([(NONE, null_mut()); SIZES]) } };
}

/// Batches no thread has, for one size, and how many. Always whole ones.
#[repr(align(128))]
struct Shared {
    taken: AtomicBool,
    batches: UnsafeCell<(*mut Free, u32)>,
}

// `batches` is only reached with `taken` set by whoever reaches it.
unsafe impl Sync for Shared {}

static SHARED: [Shared; SIZES] = [const { Shared { taken: AtomicBool::new(false), batches: UnsafeCell::new((null_mut(), 0)) } }; SIZES];

impl Shared {
    fn with<T>(&self, f: impl FnOnce(&mut (*mut Free, u32)) -> T) -> T {
        let mut tries = 0u32;
        while self.taken.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            tries += 1;
            if tries % 64 == 0 {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
        // Alone here until `taken` is cleared; `f` can't panic: it moves two pointers.
        let r = f(unsafe { &mut *self.batches.get() });
        self.taken.store(false, Ordering::Release);
        r
    }

    /// Put a whole batch aside; false if there are enough.
    fn give(&self, batch: *mut Free) -> bool {
        self.with(|(b, n)| {
            let room = *n < ASIDE;
            if room {
                unsafe { (*batch).batch = *b };
                *b = batch;
                *n += 1;
            }
            room
        })
    }

    fn take(&self) -> *mut Free {
        self.with(|(b, n)| {
            let got = *b;
            if !got.is_null() {
                *b = unsafe { (*got).batch };
                *n -= 1;
            }
            got
        })
    }
}

/// The list a layout's pieces are in, if it is a small one.
#[inline]
fn list_of(l: &Layout) -> Option<usize> {
    (l.size().wrapping_sub(1) < LARGEST && l.align() <= STEP).then(|| (l.size() - 1) / STEP)
}

/// How the system is asked for a piece of a list, whatever part of it is used.
#[inline]
fn whole(i: usize) -> Layout {
    // A multiple of 16 of at most 512, at 16.
    unsafe { Layout::from_size_align_unchecked((i + 1) * STEP, STEP) }
}

/// Give a list's pieces back to the system.
#[cold]
fn give_back(mut p: *mut Free, i: usize) {
    while !p.is_null() {
        unsafe {
            let next = (*p).next;
            System.dealloc(p as *mut u8, whole(i));
            p = next;
        }
    }
}

/// Have the processor fetch what is at `p` while it goes on: something will
/// look there soon, and it may have left its cache. `p` may be anything: no
/// one reads it here.
#[inline]
pub(crate) fn fetch<T>(p: *const T) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(p as *const i8)
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

impl Mine {
    #[inline]
    fn alloc(&self, i: usize) -> *mut u8 {
        let (list, spare) = unsafe { &mut (*self.lists.get())[i] };
        if list.head.is_null() {
            let mut got = std::mem::replace(spare, null_mut());
            if got.is_null() {
                got = SHARED[i].take();
            }
            if got.is_null() {
                return unsafe { System.alloc(whole(i)) };
            }
            *list = List { head: got, n: batch(i) };
        }
        let p = list.head;
        list.head = unsafe { (*p).next };
        // Most likely asked for next, and it says where the one after it is.
        fetch(list.head);
        list.n -= 1;
        p as *mut u8
    }

    #[inline]
    fn free(&self, p: *mut u8, i: usize) {
        let (list, spare) = unsafe { &mut (*self.lists.get())[i] };
        if list.n == batch(i) {
            let full = std::mem::replace(list, NONE).head;
            let was = std::mem::replace(spare, full);
            if !was.is_null() && !SHARED[i].give(was) {
                give_back(was, i);
            }
        }
        let p = p as *mut Free;
        unsafe { p.write(Free { next: list.head, batch: null_mut() }) };
        list.head = p;
        list.n += 1;
    }
}

/// A thread that ends gives back what it has.
impl Drop for Mine {
    fn drop(&mut self) {
        for (i, (list, spare)) in self.lists.get_mut().iter_mut().enumerate() {
            give_back(std::mem::replace(list, NONE).head, i);
            give_back(std::mem::replace(spare, null_mut()), i);
        }
    }
}

// A thread that is ending may still ask and give back once its lists are
// gone (`try_with` fails): then the system is asked, and given back to.
unsafe impl GlobalAlloc for Small {
    #[inline]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        match list_of(&l) {
            Some(i) => MINE.try_with(|m| m.alloc(i)).unwrap_or_else(|_| System.alloc(whole(i))),
            None => System.alloc(l),
        }
    }

    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        match list_of(&l) {
            Some(i) => MINE.try_with(|m| m.free(p, i)).unwrap_or_else(|_| System.dealloc(p, whole(i))),
            None => System.dealloc(p, l),
        }
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        match list_of(&l) {
            Some(_) => {
                let p = self.alloc(l);
                if !p.is_null() {
                    p.write_bytes(0, l.size());
                }
                p
            }
            None => System.alloc_zeroed(l),
        }
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let Ok(new) = Layout::from_size_align(size, l.align()) else { return null_mut() };
        match (list_of(&l), list_of(&new)) {
            (Some(a), Some(b)) if a == b => p,
            (None, None) => System.realloc(p, l, size),
            _ => {
                let to = self.alloc(new);
                if !to.is_null() {
                    std::ptr::copy_nonoverlapping(p, to, l.size().min(size));
                    self.dealloc(p, l);
                }
                to
            }
        }
    }
}
