//! A thing in the database that small writes, running together, change one at
//! a time and for a moment.
//!
//! Whoever has the database alone changes it as if the `Latch` weren't there,
//! and reads look at it the same way. Small writes go through `look`, several
//! at once, and `with`, one at a time. Nothing
//! else may touch it while they run: tests, built with checks on, stop there.

use std::cell::{Cell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::sync::RwLock;

thread_local! {
    static SMALL: Cell<bool> = const { Cell::new(false) };
}

/// Whether a small write runs on this thread.
pub fn small() -> bool {
    SMALL.get()
}

/// A small write runs on this thread until this goes.
pub struct Small(());

impl Small {
    pub fn start() -> Small {
        SMALL.set(true);
        Small(())
    }
}

impl Drop for Small {
    fn drop(&mut self) {
        SMALL.set(false);
    }
}

/// Try `f` for a moment: what small writes share is had for well under a
/// microsecond, and to sleep and be woken takes many times that.
#[inline]
pub fn soon<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    for i in 0..60u32 {
        if let Some(t) = f() {
            return Some(t);
        }
        (0..1 + i.min(20)).for_each(|_| std::hint::spin_loop());
    }
    None
}

/// Those who have the database with one that panicked stop too, rather than go
/// on from what it left.
pub(crate) const HALFWAY: &str = "another stopped halfway through a change";

#[derive(Default)]
pub struct Latch<T> {
    turn: RwLock<()>,
    it: UnsafeCell<T>,
    /// Put aside: nothing changes it any more, so anyone may look.
    still: bool,
}

// Shared between threads as `turns::Turns` lets them: many who only look, or
// small writes that take `turn`, or one alone.
unsafe impl<T: Send + Sync> Sync for Latch<T> {}

impl<T> Latch<T> {
    pub fn new(it: T) -> Self {
        Latch { turn: RwLock::new(()), it: UnsafeCell::new(it), still: false }
    }

    /// It is put aside, and is never changed again.
    pub fn put_aside(&mut self) {
        self.still = true;
    }

    /// For a small write: `f` looks at it, with others who look.
    #[inline]
    pub fn look<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        debug_assert!(SMALL.get(), "only small writes share it like this");
        let _turn = soon(|| self.turn.try_read().ok()).unwrap_or_else(|| self.turn.read().expect(HALFWAY));
        f(unsafe { &*self.it.get() })
    }

    /// For what small writes and others both run: `look`, or straight at it.
    #[inline]
    pub fn see<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        if small() {
            self.look(f)
        } else {
            f(self)
        }
    }

    /// For a small write: `f` has it to itself. It must be short, and not ask
    /// for another `Latch` in it. What it takes out is best freed after.
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        debug_assert!(SMALL.get(), "only small writes share it like this");
        debug_assert!(!self.still, "what was put aside is changed");
        let _turn = soon(|| self.turn.try_write().ok()).unwrap_or_else(|| self.turn.write().expect(HALFWAY));
        f(unsafe { &mut *self.it.get() })
    }
}

impl<T> Deref for Latch<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        debug_assert!(self.still || !SMALL.get(), "a small write looks at what others may be changing");
        unsafe { &*self.it.get() }
    }
}

impl<T> DerefMut for Latch<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        debug_assert!(!self.still, "what was put aside is changed");
        self.it.get_mut()
    }
}

impl<T> From<T> for Latch<T> {
    fn from(it: T) -> Self {
        Latch::new(it)
    }
}

impl<T: Clone> Clone for Latch<T> {
    fn clone(&self) -> Self {
        Latch::new(T::clone(self))
    }
}

impl<T: PartialEq> PartialEq for Latch<T> {
    fn eq(&self, o: &Self) -> bool {
        **self == **o
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Latch<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        T::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eight threads read it, give way and write it back one higher: any two
    /// in it at once lose a count.
    #[test]
    fn one_at_a_time_changes_it() {
        let l = Latch::new(0u64);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let _small = Small::start();
                    for _ in 0..500 {
                        l.with(|n| {
                            let was = *n;
                            std::thread::yield_now();
                            *n = was + 1;
                        });
                    }
                });
            }
        });
        assert_eq!(*l, 4000);
    }
}
