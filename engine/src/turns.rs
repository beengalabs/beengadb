//! Who may have the database, and at the same time as whom.
//!
//! - Reads: with other reads. Nothing changes meanwhile.
//! - Small writes: with other small writes. What they share they reach through
//!   a `Short`, one at a time and for a moment.
//! - Anything else: alone.
//!
//! Who waits is served: once anyone does, no one new joins those who have the
//! database. When they are done it goes to whoever has waited longest, and
//! with them to everyone waiting for the same way of having it. So each time
//! the database changes hands the longest wait ends, and reads and small
//! writes that come in turns still run many at once.

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::Thread;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Read,
    Small,
    Alone,
}

struct Waiter {
    told: AtomicBool,
    who: Thread,
}

struct Gate {
    way: Way,
    /// How many have the database now, all in this way.
    n: usize,
    waiting: VecDeque<(Way, Arc<Waiter>)>,
}

impl Gate {
    fn joins(&self, way: Way) -> bool {
        self.waiting.is_empty() && (self.n == 0 || way != Way::Alone && way == self.way)
    }
}

pub struct Turns<T> {
    gate: Mutex<Gate>,
    /// Someone panicked while changing it: it can't be trusted any more.
    broken: AtomicBool,
    what: UnsafeCell<T>,
}

// Reads and small writes share it between threads, and `Alone` hands it over whole.
unsafe impl<T: Send> Send for Turns<T> {}
unsafe impl<T: Send + Sync> Sync for Turns<T> {}

/// Someone panicked while they had it to change.
#[derive(Debug)]
pub struct Broken;

pub struct Read<'a, T>(Held<'a, T>);
/// Shared with other small writes: only a `Short` in it may be changed.
pub struct Small<'a, T>(Held<'a, T>);
pub struct Alone<'a, T>(Held<'a, T>);

struct Held<'a, T> {
    of: &'a Turns<T>,
    /// It only looks, whatever way it has it: its panic leaves nothing half done.
    looks: bool,
    /// It was had while a panic from before was on its way out, to tidy up:
    /// that one says nothing of what is done here.
    after: bool,
}

impl<T> Turns<T> {
    pub fn new(what: T) -> Self {
        Turns { gate: Mutex::new(Gate { way: Way::Read, n: 0, waiting: VecDeque::new() }), broken: AtomicBool::new(false), what: UnsafeCell::new(what) }
    }

    pub fn into_inner(self) -> Result<T, Broken> {
        if self.broken.into_inner() { Err(Broken) } else { Ok(self.what.into_inner()) }
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        crate::latch::soon(|| self.gate.try_lock().ok()).unwrap_or_else(|| self.gate.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn enter(&self, way: Way) -> Result<Held<'_, T>, Broken> {
        let mut g = self.gate();
        if g.joins(way) {
            g.way = way;
            g.n += 1;
            drop(g);
        } else {
            let me = Arc::new(Waiter { told: AtomicBool::new(false), who: std::thread::current() });
            g.waiting.push_back((way, me.clone()));
            drop(g);
            while !me.told.load(Ordering::Acquire) {
                std::thread::park();
            }
        }
        self.whole(Held { of: self, looks: way == Way::Read, after: std::thread::panicking() })
    }

    /// Given only while it can be trusted; otherwise let go again at once.
    fn whole<'a>(&self, h: Held<'a, T>) -> Result<Held<'a, T>, Broken> {
        if self.broken.load(Ordering::Acquire) {
            return Err(Broken);
        }
        Ok(h)
    }

    pub fn read(&self) -> Result<Read<'_, T>, Broken> {
        self.enter(Way::Read).map(Read)
    }

    pub fn small(&self) -> Result<Small<'_, T>, Broken> {
        self.enter(Way::Small).map(Small)
    }

    /// `small`, for one who only looks.
    pub fn beside(&self) -> Result<Small<'_, T>, Broken> {
        self.enter(Way::Small).map(looking)
    }

    /// `beside`, if that needs no waiting.
    pub fn try_beside(&self) -> Option<Result<Small<'_, T>, Broken>> {
        self.try_enter(Way::Small).map(|r| r.map(looking))
    }

    pub fn alone(&self) -> Result<Alone<'_, T>, Broken> {
        self.enter(Way::Alone).map(Alone)
    }

    /// `enter`, if that needs no waiting.
    fn try_enter(&self, way: Way) -> Option<Result<Held<'_, T>, Broken>> {
        {
            let mut g = self.gate();
            if !g.joins(way) {
                return None;
            }
            g.way = way;
            g.n += 1;
        }
        Some(self.whole(Held { of: self, looks: way == Way::Read, after: std::thread::panicking() }))
    }

    pub fn try_read(&self) -> Option<Result<Read<'_, T>, Broken>> {
        self.try_enter(Way::Read).map(|r| r.map(Read))
    }

    pub fn try_small(&self) -> Option<Result<Small<'_, T>, Broken>> {
        self.try_enter(Way::Small).map(|r| r.map(Small))
    }

    /// `alone`, if no one has it or waits for it.
    pub fn try_alone(&self) -> Option<Result<Alone<'_, T>, Broken>> {
        self.try_enter(Way::Alone).map(|r| r.map(Alone))
    }
}

fn looking<T>(mut h: Held<'_, T>) -> Small<'_, T> {
    h.looks = true;
    Small(h)
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        if !self.looks && !self.after && std::thread::panicking() {
            self.of.broken.store(true, Ordering::Release);
        }
        let mut next = Vec::new();
        {
            let mut g = self.of.gate();
            g.n -= 1;
            if g.n == 0 {
                if let Some((way, first)) = g.waiting.pop_front() {
                    next.push(first);
                    if way != Way::Alone {
                        g.waiting.retain(|(w, x)| {
                            if *w == way {
                                next.push(x.clone());
                            }
                            *w != way
                        });
                    }
                    (g.way, g.n) = (way, next.len());
                }
            }
        }
        for w in next {
            // Its thread may go on, and end, as soon as it is told.
            let who = w.who.clone();
            w.told.store(true, Ordering::Release);
            who.unpark();
        }
    }
}

impl<T> Alone<'_, T> {
    /// Take it away for good: whoever asks for it from now on is told it can't be had.
    pub fn close(mut self, empty: T) -> T {
        self.0.of.broken.store(true, Ordering::Release);
        std::mem::replace(&mut *self, empty)
    }
}

impl<T> Deref for Read<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // Only reads have it.
        unsafe { &*self.0.of.what.get() }
    }
}

impl<T> Deref for Small<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // Only small writes have it, and those change nothing but what is in a `Short`.
        unsafe { &*self.0.of.what.get() }
    }
}

impl<T> Deref for Alone<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.0.of.what.get() }
    }
}

impl<T> DerefMut for Alone<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // No one else has it.
        unsafe { &mut *self.0.of.what.get() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::SeqCst};
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    fn waiting<T>(t: &Turns<T>, n: usize) {
        let from = Instant::now();
        while t.gate().waiting.len() < n {
            assert!(from.elapsed() < Duration::from_secs(5), "someone who has to wait doesn't");
            std::thread::yield_now();
        }
    }

    /// Reads never see a small write or one alone, and one alone sees no one.
    /// From many threads, with who is inside counted as they come and go.
    #[test]
    fn only_those_who_may_have_it_together_do() {
        let t = Turns::new([AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)]);
        let (most, done) = ([AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)], AtomicU64::new(0));
        let until = Instant::now() + Duration::from_millis(400);
        std::thread::scope(|s| {
            for w in 0..12u64 {
                let (t, most, done) = (&t, &most, &done);
                s.spawn(move || {
                    let mut r = 0x9e37_79b9u64 ^ (w << 20);
                    let inside = |x: &[AtomicI64; 3], me: usize| {
                        let n = x[me].fetch_add(1, SeqCst) + 1;
                        most[me].fetch_max(n, SeqCst);
                        for _ in 0..50 {
                            std::hint::spin_loop();
                        }
                        for (i, c) in x.iter().enumerate() {
                            let n = c.load(SeqCst);
                            assert!(if i == me { n == 1 || me < 2 } else { n == 0 }, "{me} has it with {n} of {i}");
                        }
                        x[me].fetch_sub(1, SeqCst);
                    };
                    while Instant::now() < until {
                        r ^= r << 13;
                        r ^= r >> 7;
                        r ^= r << 17;
                        match r % 8 {
                            0..3 => inside(&t.read().unwrap(), 0),
                            3..6 => inside(&t.small().unwrap(), 1),
                            6 => inside(&t.alone().unwrap(), 2),
                            _ => drop(t.try_alone().map(|a| inside(&a.unwrap(), 2))),
                        }
                        done.fetch_add(1, SeqCst);
                    }
                });
            }
        });
        assert!(done.into_inner() > 1000);
        let most = most.map(AtomicI64::into_inner);
        assert!(most[0] > 1 && most[1] > 1 && most[2] == 1, "reads and small writes are to be several at once: {most:?}");
        let g = t.gate();
        assert_eq!((g.n, g.waiting.len()), (0, 0));
    }

    /// Each way of having it beside each other, one pair at a time: only two
    /// reads or two small writes have it together.
    #[test]
    fn each_way_beside_each_other() {
        let ways = [Way::Read, Way::Small, Way::Alone];
        for (a, b) in ways.into_iter().flat_map(|a| ways.map(|b| (a, b))) {
            let t = Turns::new(());
            let (say, hear) = channel();
            std::thread::scope(|s| {
                let first = t.enter(a).unwrap();
                s.spawn(|| {
                    let _h = t.enter(b).unwrap();
                    say.send(()).unwrap();
                });
                if a == b && a != Way::Alone {
                    hear.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| panic!("{b:?} waits for {a:?}"));
                } else {
                    waiting(&t, 1);
                    assert!(hear.try_recv().is_err(), "{b:?} goes in beside {a:?}");
                }
                if a != b || a == Way::Alone {
                    assert!(t.try_alone().is_none(), "one alone goes in beside {a:?}");
                }
                drop(first);
            });
        }
    }

    /// Once someone waits, those who come after don't go before them, and
    /// everyone waiting for the same way goes in with the first of them.
    #[test]
    fn who_waits_longest_is_next_with_all_of_their_kind() {
        let t = Turns::new(());
        let (say, hear) = channel();
        std::thread::scope(|s| {
            let first = t.read().unwrap();
            // In this order: a small write, one alone, a read, another small write.
            for (i, way) in ["small", "alone", "read", "small"].into_iter().enumerate() {
                let (t, say) = (&t, say.clone());
                s.spawn(move || {
                    let _h = match way {
                        "small" => t.enter(Way::Small),
                        "alone" => t.enter(Way::Alone),
                        _ => t.enter(Way::Read),
                    }
                    .unwrap();
                    say.send((i, t.gate().n)).unwrap();
                    // Both small writes are inside before either goes.
                    std::thread::sleep(Duration::from_millis(30));
                });
                waiting(t, i + 1);
            }
            assert!(t.try_alone().is_none());
            assert!(hear.try_recv().is_err(), "someone went in beside a read, or before those who wait");
            drop(first);
            let mut got: Vec<_> = (0..4).map(|_| hear.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
            got[..2].sort();
            assert_eq!(got, [(0, 2), (3, 2), (1, 1), (2, 1)]);
        });
    }

    /// A steady run of small writes doesn't keep one that needs it alone out.
    #[test]
    fn no_one_is_kept_out() {
        let t = Turns::new(());
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    while !stop.load(SeqCst) {
                        let _h = t.small().unwrap();
                        std::thread::sleep(Duration::from_micros(200));
                    }
                });
            }
            let from = Instant::now();
            for _ in 0..50 {
                drop(t.alone().unwrap());
                drop(t.read().unwrap());
            }
            let took = from.elapsed();
            stop.store(true, SeqCst);
            assert!(took < Duration::from_secs(5), "{took:?}");
        });
    }

    /// A panic while changing it stops everyone, those who wait included; a
    /// read's doesn't.
    #[test]
    fn a_panic_halfway_through_a_change_stops_everyone() {
        for way in [Way::Read, Way::Small, Way::Alone] {
            let t = Turns::new(());
            std::thread::scope(|s| {
                let one = s.spawn(|| {
                    let _h = t.enter(way).unwrap();
                    waiting(&t, 1);
                    std::panic::resume_unwind(Box::new("on purpose"));
                });
                while t.gate().n == 0 {
                    std::thread::yield_now();
                }
                let other = if way == Way::Read { Way::Alone } else { Way::Read };
                assert_eq!(t.enter(other).is_err(), way != Way::Read, "after a panic in {way:?}");
                assert!(one.join().is_err());
            });
            assert_eq!(t.alone().is_err(), way != Way::Read);
            assert_eq!(t.try_alone().expect("no one has it").is_err(), way != Way::Read);
            assert_eq!(t.gate().n, 0);
        }
    }

    /// As a report's `Folding` does while its panic unwinds.
    struct Tidy<'a>(&'a Turns<u32>);
    impl Drop for Tidy<'_> {
        fn drop(&mut self) {
            // As `Folding` does: whole, and with nothing wrong.
            if let Ok(mut d) = self.0.alone() {
                *d += 1;
            }
        }
    }

    #[test]
    fn who_has_it_whole_during_an_unwind_does_not_break_it() {
        let t = Turns::new(0);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _tidy = Tidy(&t);
            std::panic::resume_unwind(Box::new("with no database"));
        }));
        assert!(r.is_err());
        assert!(t.read().is_ok(), "the database is stopped, though no one panicked while they had it");
    }
}
