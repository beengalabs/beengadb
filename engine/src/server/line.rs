//! The line of statements that each need the database to themselves.
//!
//! Waking a sleeping thread costs more than a short statement does. If every
//! connection took the lock for its own statement, the database would stand
//! idle at each handover. So whoever has the database runs, after its own
//! statement, the short ones waiting in line, lets the database go once, has
//! the log written once for all of them, and tells their connections.
//!
//! - Only a job marked quick is run for someone else. Any other is given the
//!   database by its own thread when its turn comes, so no connection is kept
//!   from its answer by another's long statement.
//! - "Quick" is a guess, and can be wrong. A connection whose job has run
//!   finds that out by itself within milliseconds, told or not.
//! - Jobs run in the order they came.
//! - A quick job can be sent in by a thread that goes on with other work
//!   (`Line::send`): its result is handed to a function instead of a thread
//!   that waits. Such a job has no thread of its own to take the database, so
//!   whoever has it takes it once more for such jobs before it is passed on.

use crate::turns::Turns;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::Thread;
use std::time::{Duration, Instant};

thread_local! {
    /// How long this thread looks for its turn before it sleeps.
    pub static SPIN: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// How long a thread that looks for its turn also looks for the database
/// itself, before it sleeps until it is free. A read has it for some
/// microseconds, and sleeping and being woken take longer.
const NEAR: Duration = Duration::from_micros(40);

/// Try `f` until it gives something, for `NEAR` at most. None at once on a
/// thread that doesn't look: the caller then waits its turn asleep, as ever,
/// so no one is passed over for longer than that.
pub fn soon<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    if SPIN.with(|s| s.get()).is_zero() {
        return None;
    }
    let from = Instant::now();
    loop {
        if let Some(t) = f() {
            return Some(t);
        }
        if from.elapsed() >= NEAR {
            return None;
        }
        for _ in 0..8 {
            std::hint::spin_loop();
        }
    }
}

pub type Job<D, R> = Box<dyn FnOnce(&mut D) -> R + Send>;

/// The most jobs run for others, and the longest to go on starting them,
/// before the database is let go: reads wait meanwhile.
const MOST: usize = 64;
/// How often one who has the database takes it again for jobs sent in. More
/// kept its own client waiting and gave nothing.
const ROUNDS: usize = 1;
const LONGEST: Duration = Duration::from_millis(1);
/// How long a connection in line sleeps before it looks for itself, at first
/// and at most.
const LOOK: (Duration, Duration) = (Duration::from_millis(2), Duration::from_millis(50));

pub enum At<D, R> {
    /// Nothing yet: only one who waits sees this.
    InLine,
    /// The database is this one's to take, for its own job first.
    Lead(Job<D, R>),
    Ran(R),
    /// Whoever was running the job panicked.
    Gone,
}

struct Place<D, R> {
    at: Mutex<At<D, R>>,
    /// Something was put in `at`: looked at without taking it.
    told: AtomicBool,
    who: Thread,
}

impl<D, R> Place<D, R> {
    fn set(&self, at: At<D, R>) {
        *self.at.lock().unwrap_or_else(|e| e.into_inner()) = at;
        self.told.store(true, Ordering::Release);
    }
}

/// Takes what came of a job that was sent in. Called on whichever thread ran
/// it, as soon as it has run, with the database still held: it must be quick,
/// must not panic and must not want the database. Called only once the batch
/// was over, it cost a quarter of the speed with 8 clients.
pub type To<D, R> = Box<dyn FnOnce(At<D, R>) + Send>;

enum Who<D, R> {
    /// A thread that waits.
    Here(Arc<Place<D, R>>),
    Sent(To<D, R>),
}

struct Waiting<D, R> {
    who: Who<D, R>,
    job: Job<D, R>,
    quick: bool,
}

struct Queue<D, R> {
    jobs: VecDeque<Waiting<D, R>>,
    /// Someone has the database, or was told to take it.
    busy: bool,
}

pub struct Line<D, R> {
    queue: Mutex<Queue<D, R>>,
}

impl<D, R> Default for Line<D, R> {
    fn default() -> Self {
        Line { queue: Mutex::new(Queue { jobs: VecDeque::new(), busy: false }) }
    }
}

/// Has the database's turn: passes it on when dropped, a panic included, so
/// the line never stops.
struct Turn<'a, D, R> {
    line: &'a Line<D, R>,
    passed: bool,
    /// Those whose jobs ran and who are still to be told.
    ran: Vec<Arc<Place<D, R>>>,
    /// The one whose job is running now.
    now: Option<Who<D, R>>,
}

impl<D, R> Turn<'_, D, R> {
    fn pass(&mut self) {
        if std::mem::replace(&mut self.passed, true) {
            return;
        }
        let next = {
            let mut q = self.line.lock();
            let next = q.jobs.pop_front();
            q.busy = next.is_some();
            next
        };
        if let Some(w) = next {
            match w.who {
                Who::Here(p) => {
                    p.set(At::Lead(w.job));
                    p.who.unpark();
                }
                Who::Sent(to) => to(At::Lead(w.job)),
            }
        }
    }

    /// Tell those whose jobs ran.
    fn tell(&mut self) {
        for p in self.ran.drain(..) {
            p.who.unpark();
        }
    }
}

impl<D, R> Drop for Turn<'_, D, R> {
    fn drop(&mut self) {
        match self.now.take() {
            Some(Who::Here(p)) => {
                p.set(At::Gone);
                p.who.unpark();
            }
            Some(Who::Sent(to)) => to(At::Gone),
            None => {}
        }
        self.pass();
        self.tell();
    }
}

impl<D, R> Line<D, R> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue<D, R>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `job` with the database to itself, in turn. None if the database
    /// can't be used any more: a statement panicked while it had it.
    /// `upto` says how far in the log a result needs written, and `write`
    /// writes that far, called without the database: a connection must still
    /// make sure of its own result, which is then quick.
    pub fn run(&self, db: &Turns<D>, job: Job<D, R>, quick: bool, upto: fn(&R) -> u64, write: &dyn Fn(u64)) -> Option<R> {
        let mut q = self.lock();
        if !q.busy {
            q.busy = true;
            drop(q);
            return self.lead(db, job, upto, write);
        }
        let place = Arc::new(Place { at: Mutex::new(At::InLine), told: AtomicBool::new(false), who: std::thread::current() });
        q.jobs.push_back(Waiting { who: Who::Here(Arc::clone(&place)), job, quick });
        drop(q);
        let mut look = LOOK.0;
        // One of a few threads serving everyone looks for a moment before it
        // sleeps: its turn is nearly always sooner than it could be woken.
        let spin = SPIN.with(|s| s.get());
        if !spin.is_zero() {
            let from = Instant::now();
            while !place.told.load(Ordering::Acquire) && from.elapsed() < spin {
                for _ in 0..16 {
                    std::hint::spin_loop();
                }
            }
        }
        loop {
            if !place.told.load(Ordering::Acquire) {
                std::thread::park_timeout(look);
            }
            look = (look * 2).min(LOOK.1);
            let at = std::mem::replace(&mut *place.at.lock().unwrap_or_else(|e| e.into_inner()), At::InLine);
            match at {
                At::InLine => {}
                At::Lead(job) => return self.lead(db, job, upto, write),
                At::Ran(r) => return Some(r),
                At::Gone => return None,
            }
        }
    }

    /// Send in a quick job: `to` is given what came of it. The job back if no
    /// one has the database, which is then the caller's: it must `lead`.
    pub fn send(&self, job: Job<D, R>, to: To<D, R>) -> Option<Job<D, R>> {
        let mut q = self.lock();
        if !q.busy {
            q.busy = true;
            return Some(job);
        }
        q.jobs.push_back(Waiting { who: Who::Sent(to), job, quick: true });
        None
    }

    /// Run `job` with the turn at the database, which is this one's: `send`
    /// gave the job back, or `At::Lead` came. The rest is as in `run`.
    pub fn lead(&self, db: &Turns<D>, job: Job<D, R>, upto: fn(&R) -> u64, write: &dyn Fn(u64)) -> Option<R> {
        let mut turn = Turn { line: self, passed: false, ran: Vec::new(), now: None };
        let have = || soon(|| db.try_alone()).unwrap_or_else(|| db.alone()).ok();
        let mut d = have()?;
        let mine = job(&mut d);
        let mut far = upto(&mine);
        self.others(&mut turn, &mut d, &mut far, upto);
        drop(d);
        // One sent in has no thread that waits, and to call one takes longer
        // than the job. Others read, and those whose jobs ran are told, in between.
        for _ in 0..ROUNDS {
            if !matches!(self.lock().jobs.front(), Some(Waiting { who: Who::Sent(_), .. })) {
                break;
            }
            if !turn.ran.is_empty() {
                write(far);
            }
            turn.tell();
            let mut d = have()?;
            self.others(&mut turn, &mut d, &mut far, upto);
        }
        turn.pass();
        if !turn.ran.is_empty() {
            write(far);
        }
        turn.tell();
        Some(mine)
    }

    /// Run the quick jobs in line.
    fn others(&self, turn: &mut Turn<'_, D, R>, d: &mut D, far: &mut u64, upto: fn(&R) -> u64) {
        let start = Instant::now();
        for _ in 0..MOST {
            let next = {
                let mut q = self.lock();
                match q.jobs.front() {
                    Some(w) if w.quick => q.jobs.pop_front(),
                    _ => None,
                }
            };
            let Some(w) = next else { break };
            turn.now = Some(w.who);
            let r = (w.job)(d);
            *far = (*far).max(upto(&r));
            match turn.now.take() {
                Some(Who::Here(p)) => {
                    p.set(At::Ran(r));
                    turn.ran.push(p);
                }
                Some(Who::Sent(to)) => to(At::Ran(r)),
                None => unreachable!("put there above"),
            }
            if start.elapsed() >= LONGEST {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    type L = Line<Vec<u64>, u64>;

    fn push(n: u64) -> Job<Vec<u64>, u64> {
        Box::new(move |d| {
            d.push(n);
            d.len() as u64
        })
    }

    fn in_line(l: &L, n: usize) {
        while l.lock().jobs.len() < n {
            std::thread::yield_now();
        }
    }

    /// A thread that looks for the database takes it once it is free, goes to
    /// sleep for it after a moment, and hears that it can't be used. One that
    /// doesn't look isn't kept busy.
    #[test]
    fn looking_for_the_database_ends_soon() {
        let tries = Cell::new(0u64);
        let look = |n: u64| {
            tries.set(0);
            soon(|| {
                tries.set(tries.get() + 1);
                (tries.get() >= n).then_some(7)
            })
        };
        assert_eq!((look(1), tries.get()), (None, 0), "it doesn't look");
        SPIN.set(Duration::from_micros(50));
        assert_eq!((look(1), tries.get()), (Some(7), 1));
        // On a busy computer this thread may be stopped for longer than it looks.
        assert!((0..100).any(|_| (look(3), tries.get()) == (Some(7), 3)), "it gives up before the third try");
        let from = Instant::now();
        assert_eq!(look(u64::MAX), None);
        assert!(from.elapsed() >= NEAR && from.elapsed() < Duration::from_secs(2));
        // Held for longer than it looks: it still has its turn, and what a
        // panic left is still refused.
        let (l, db) = (L::default(), Turns::new(Vec::new()));
        let held = db.read().unwrap();
        std::thread::scope(|s| {
            let (l, db) = (&l, &db);
            let w = s.spawn(move || {
                SPIN.set(Duration::from_micros(50));
                l.run(db, push(1), true, |r| *r, &|_| {})
            });
            std::thread::sleep(Duration::from_millis(20));
            drop(held);
            assert_eq!(w.join().unwrap(), Some(1));
            let _ = s.spawn(move || {
                let _d = db.alone().unwrap();
                panic!("planned");
            }).join();
        });
        assert_eq!(l.run(&db, push(2), true, |r| *r, &|_| {}), None);
        SPIN.set(Duration::ZERO);
    }

    /// Jobs sent in, among those of threads that wait: each runs once, what
    /// came of it goes where it was sent for, and one passed on is led by
    /// whoever it was given to. After a panic everyone hears of it.
    #[test]
    fn a_job_sent_in_is_answered_once_where_it_was_sent_for() {
        use std::sync::mpsc::Receiver;
        let (l, db) = (L::default(), Turns::new(Vec::new()));
        let given = AtomicUsize::new(0);
        let lead = |job: Job<Vec<u64>, u64>| l.lead(&db, job, |r| *r, &|_| {}).unwrap();
        // What comes for `r`, whoever has to run it.
        let got = |r: &Receiver<At<Vec<u64>, u64>>| match r.recv_timeout(Duration::from_secs(20)).expect("forgotten") {
            At::Ran(at) => at,
            At::Lead(job) => {
                given.fetch_add(1, Ordering::SeqCst);
                lead(job)
            }
            _ => panic!("no one panicked"),
        };
        std::thread::scope(|s| {
            for t in 0..12u64 {
                let (l, db, got, lead) = (&l, &db, &got, &lead);
                s.spawn(move || {
                    for i in 0..500u64 {
                        let tag = t * 1000 + i;
                        let at = if t % 3 == 0 {
                            l.run(db, push(tag), i % 2 == 0, |r| *r, &|_| {}).unwrap()
                        } else {
                            let (tell, told) = channel();
                            match l.send(push(tag), Box::new(move |at| drop(tell.send(at)))) {
                                Some(job) => lead(job),
                                None => {
                                    let at = got(&told);
                                    assert!(told.try_recv().is_err(), "told twice");
                                    at
                                }
                            }
                        };
                        assert_eq!(db.read().unwrap()[at as usize - 1], tag);
                    }
                });
            }
        });
        let d = db.read().unwrap().clone();
        assert_eq!(d.len(), 6000);
        for t in 0..12u64 {
            assert_eq!(d.iter().copied().filter(|x| x / 1000 == t).collect::<Vec<_>>(), (0..500).map(|i| t * 1000 + i).collect::<Vec<_>>());
        }
        assert!(!l.lock().busy, "the turn is left taken");
        assert!(l.lock().jobs.is_empty(), "a job is left");
        // Whether one who sent a job had the turn there is chance: `first`, below, has it.
        // More than one who has the database runs: the rest are passed on, not left.
        let many = 3 * MOST;
        let (tell, told) = channel();
        let first = l.send(push(1), Box::new(|_| panic!("no one has it"))).expect("the turn");
        for _ in 0..many {
            let tell = tell.clone();
            assert!(l.send(push(2), Box::new(move |at| drop(tell.send(at)))).is_none());
        }
        lead(first);
        given.store(0, Ordering::SeqCst);
        (0..many).for_each(|_| {
            got(&told);
        });
        assert!(given.load(Ordering::SeqCst) > 0 && !l.lock().busy);
        // One that panics takes no other with it unheard.
        let first = l.send(push(3), Box::new(|_| {})).expect("the turn");
        let (tell, told) = channel();
        for i in 0..3 {
            let tell = tell.clone();
            let job: Job<Vec<u64>, u64> = if i == 1 { Box::new(|_| panic!("planned")) } else { push(4) };
            assert!(l.send(job, Box::new(move |at| drop(tell.send((i, at))))).is_none());
        }
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lead(first))).is_err());
        let hear = || told.recv_timeout(Duration::from_secs(20)).expect("not told");
        assert!(matches!(hear(), (0, At::Ran(_))) && matches!(hear(), (1, At::Gone)));
        let (2, At::Lead(job)) = hear() else { panic!("the turn isn't passed on") };
        assert_eq!(l.lead(&db, job, |r| *r, &|_| {}), None, "it can't be used any more");
        assert!(!l.lock().busy);
    }

    /// Every job runs once, a thread's own in the order it sent them, and each
    /// gets its own result, with quick ones and others mixed.
    #[test]
    fn every_job_runs_once_and_its_result_goes_to_whoever_sent_it() {
        let (l, db) = (L::default(), Turns::new(Vec::new()));
        std::thread::scope(|s| {
            for t in 0..16u64 {
                let (l, db) = (&l, &db);
                s.spawn(move || {
                    for i in 0..500u64 {
                        let tag = t * 1000 + i;
                        let at = l.run(db, push(tag), (t + i) % 7 != 0, |r| *r, &|_| {}).unwrap();
                        assert_eq!(db.read().unwrap()[at as usize - 1], tag);
                    }
                });
            }
        });
        let d = db.into_inner().unwrap();
        assert_eq!(d.len(), 8000);
        for t in 0..16u64 {
            let mine: Vec<u64> = d.iter().copied().filter(|x| x / 1000 == t).collect();
            assert_eq!(mine, (0..500).map(|i| t * 1000 + i).collect::<Vec<_>>());
        }
        assert!(!l.lock().busy && l.lock().jobs.is_empty());
    }

    /// Those waiting are run by whoever has the database, the log is written
    /// once for them all and far enough, and they are told after that. One that
    /// wakes by itself may see its result sooner, and then makes sure of it
    /// (`run`): so it is tried again, and told too soon each time is a fault.
    #[test]
    fn a_batch_is_written_once_before_anyone_is_told() {
        let early: Vec<usize> = (0..20).map(|_| told_before_it_is_written()).take_while(|n| *n > 0).collect();
        assert!(early.len() < 20, "told before the log was written, each time: {early:?}");
    }

    /// How many of ten were told by when the log was written, once.
    fn told_before_it_is_written() -> usize {
        let (l, db) = (L::default(), Turns::new(Vec::new()));
        let (writes, far, told, early) = (AtomicUsize::new(0), AtomicU64::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        let (go, wait) = channel::<()>();
        std::thread::scope(|s| {
            let (l, db, writes, far, told, early) = (&l, &db, &writes, &far, &told, &early);
            s.spawn(move || {
                let job: Job<Vec<u64>, u64> = Box::new(move |d| {
                    wait.recv().unwrap();
                    d.push(0);
                    1
                });
                l.run(db, job, true, |r| *r, &|n| {
                    // Long enough for those told to have woken.
                    std::thread::sleep(Duration::from_millis(1));
                    early.store(told.load(Ordering::SeqCst), Ordering::SeqCst);
                    writes.fetch_add(1, Ordering::SeqCst);
                    far.store(n, Ordering::SeqCst);
                })
                .unwrap();
            });
            while !l.lock().busy {
                std::thread::yield_now();
            }
            for n in 1..=10 {
                s.spawn(move || {
                    l.run(db, push(n), true, |r| *r, &|_| panic!("someone else led")).unwrap();
                    told.fetch_add(1, Ordering::SeqCst);
                });
                in_line(l, n as usize);
            }
            go.send(()).unwrap();
        });
        assert_eq!(*db.read().unwrap(), (0..=10).collect::<Vec<u64>>(), "in the order they came");
        assert_eq!((writes.load(Ordering::SeqCst), far.load(Ordering::SeqCst)), (1, 11));
        early.into_inner()
    }

    /// With more in line than one batch, and those sent in: the log is written
    /// for the first batch before the next is begun, so whoever waited in line
    /// isn't kept back by the second.
    #[test]
    fn a_batch_is_written_before_the_next_is_begun() {
        let (l, db) = (L::default(), Turns::new(Vec::new()));
        let writes = Mutex::new(Vec::new());
        let (go, wait) = channel::<()>();
        std::thread::scope(|s| {
            let (l, db, writes) = (&l, &db, &writes);
            s.spawn(move || {
                let job: Job<Vec<u64>, u64> = Box::new(move |d| {
                    wait.recv().unwrap();
                    d.push(0);
                    1
                });
                // How far it is written, and how many jobs had run by then.
                l.run(db, job, true, |r| *r, &|n| writes.lock().unwrap().push((n, db.read().unwrap().len()))).unwrap();
            });
            while !l.lock().busy {
                std::thread::yield_now();
            }
            s.spawn(move || l.run(db, push(1), true, |r| *r, &|_| {}).unwrap());
            in_line(l, 1);
            for n in 0..MOST as u64 + 10 {
                assert!(l.send(push(n + 2), Box::new(|_| {})).is_none());
            }
            go.send(()).unwrap();
        });
        let w = writes.into_inner().unwrap();
        let (far, ran) = *w.first().expect("written");
        assert_eq!(far, ran as u64, "all that ran, and nothing after it");
        assert!(ran >= 2 && ran <= MOST + 1, "{ran} jobs ran before anything was written");
    }

    /// A long job is run by its own thread; one that ran just before it, or
    /// in a batch with a wrong guess, has its result long before it ends.
    #[test]
    fn a_long_job_keeps_no_one_from_an_answer_they_have() {
        for guessed_quick in [false, true] {
            let (l, db) = (L::default(), Turns::new(Vec::new()));
            let (go, wait) = channel::<()>();
            let (end, ended) = channel::<()>();
            let (short, short_done) = channel::<()>();
            std::thread::scope(|s| {
                let (l, db) = (&l, &db);
                s.spawn(move || l.run(db, Box::new(move |_| wait.recv().map(|_| 0).unwrap()), true, |r| *r, &|_| {}));
                while !l.lock().busy {
                    std::thread::yield_now();
                }
                s.spawn(move || {
                    l.run(db, push(1), true, |r| *r, &|_| {}).unwrap();
                    short.send(()).unwrap();
                });
                in_line(l, 1);
                s.spawn(move || l.run(db, Box::new(move |_| ended.recv().map(|_| 0).unwrap()), guessed_quick, |r| *r, &|_| {}));
                in_line(l, 2);
                go.send(()).unwrap();
                // The long job ends only after the short one's answer is here.
                short_done.recv_timeout(Duration::from_secs(20)).expect("kept waiting by the long job");
                end.send(()).unwrap();
            });
        }
    }

    /// A connection is told when its turn comes, and doesn't find it out by
    /// looking: thirty turns, one after another, take no time to speak of.
    #[test]
    fn a_turn_is_passed_on_at_once() {
        let mut best = Duration::MAX;
        for _ in 0..5 {
            let (l, db) = (L::default(), Turns::new(Vec::new()));
            let (go, wait) = channel::<()>();
            std::thread::scope(|s| {
                let (l, db) = (&l, &db);
                s.spawn(move || l.run(db, Box::new(move |_| wait.recv().map(|_| 0).unwrap()), true, |r| *r, &|_| {}));
                while !l.lock().busy {
                    std::thread::yield_now();
                }
                let hs: Vec<_> = (0..30).map(|n| s.spawn(move || l.run(db, push(n), false, |r| *r, &|_| {}).unwrap())).collect();
                in_line(l, 30);
                // By now each looks for itself only every 50 ms.
                std::thread::sleep(Duration::from_millis(150));
                let t = Instant::now();
                go.send(()).unwrap();
                hs.into_iter().for_each(|h| {
                    h.join().unwrap();
                });
                best = best.min(t.elapsed());
            });
        }
        assert!(best < Duration::from_millis(100), "{best:?}");
    }

    /// Whoever has the database runs no job marked as maybe long: its own
    /// answer doesn't wait for one.
    #[test]
    fn whoever_leads_leaves_a_long_job_to_its_own_thread() {
        let (l, db) = (L::default(), Turns::new(Vec::new()));
        let (go, wait) = channel::<()>();
        let (end, ended) = channel::<()>();
        let (led, lead_done) = channel::<()>();
        std::thread::scope(|s| {
            let (l, db) = (&l, &db);
            s.spawn(move || {
                l.run(db, Box::new(move |_| wait.recv().map(|_| 0).unwrap()), true, |r| *r, &|_| {}).unwrap();
                led.send(()).unwrap();
            });
            while !l.lock().busy {
                std::thread::yield_now();
            }
            s.spawn(move || {
                let own = std::thread::current().id();
                l.run(db, Box::new(move |_| {
                    assert_eq!(std::thread::current().id(), own);
                    ended.recv().map(|_| 0).unwrap()
                }), false, |r| *r, &|_| {}).unwrap();
            });
            in_line(l, 1);
            go.send(()).unwrap();
            let r = lead_done.recv_timeout(Duration::from_secs(20));
            end.send(()).unwrap();
            r.expect("kept waiting by the long job");
        });
    }

    /// A job that panics takes down its own thread or, run for another, the
    /// one that ran it; everyone else in line is told the database is gone.
    #[test]
    fn a_panic_leaves_no_one_waiting() {
        for own in [true, false] {
            let (l, db) = (Arc::new(L::default()), Arc::new(Turns::new(Vec::new())));
            let (go, wait) = channel::<()>();
            let bad = || -> Job<Vec<u64>, u64> { Box::new(|_| panic!("planned")) };
            let mut hs = Vec::new();
            {
                let (l, db) = (l.clone(), db.clone());
                hs.push(std::thread::spawn(move || {
                    l.run(&db, Box::new(move |_| { wait.recv().unwrap(); if own { panic!("planned") } 0 }), true, |r| *r, &|_| {})
                }));
            }
            while !l.lock().busy {
                std::thread::yield_now();
            }
            for n in 1..=5usize {
                let (l2, db) = (l.clone(), db.clone());
                let job = if n == 2 { bad() } else { push(n as u64) };
                hs.push(std::thread::spawn(move || l2.run(&db, job, true, |r| *r, &|_| {})));
                in_line(&l, n);
            }
            go.send(()).unwrap();
            let got: Vec<Option<Option<u64>>> = hs.into_iter().map(|h| h.join().ok()).collect();
            // The first panicked either way. With `own` none of the rest ran;
            // without, the one before the bad job did.
            assert_eq!(got, vec![None, Some(if own { None } else { Some(1) }), Some(None), Some(None), Some(None), Some(None)]);
            assert!(!l.lock().busy && l.lock().jobs.is_empty());
        }
    }
}
