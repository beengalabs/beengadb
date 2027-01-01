//! A few threads that serve every connection.
//!
//! With a thread for each connection, every message wakes a thread that has
//! slept, and with hundreds of them the machine spends more on that than on
//! the statements. Here connections are shared out over a few crews. In each,
//! one thread at a time leads: it asks the system which connections have sent
//! something, answers them one after the other, and writes the log once for
//! all of them before any is told that its change is kept.
//!
//! - One statement must not hold up the crew's other connections. A leader
//!   that has to wait for another's transaction hands the lead over first;
//!   one that is long at a statement is found by `watch`, which gives the
//!   lead to another thread. The first ends what it is at, and is spare then.
//! - A connection's messages are answered in order, by one thread at a time:
//!   whoever serves it has taken its `Task` out of its place.
//! - Answers that wait for the disk go to a thread of the crew that only waits
//!   and sends, `teller`. The leader goes on serving, and what it answers
//!   meanwhile is safe with the next sync, all at once.
//! - A quick change that has to wait for its turn at the database is sent in,
//!   and its connection set aside: the leader goes on with the others. Whoever
//!   has the database runs it and puts what came of it in the crew's `came`,
//!   from where the connection is gone on with.
//! - The lead is one number, `lead`: twice the count of leaders so far, plus
//!   one while the leader is at work. It is changed only from the value it was
//!   seen with, so a leader and `watch` can't both decide.

use super::{line, Db, Held, Server, Session, Step, Wire};
use crate::log::Group;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::Thread;
use std::time::Duration;

/// How long a leader may be at one connection before another takes the lead.
const LONG: Duration = Duration::from_millis(1);
/// With nothing asked of any crew for this many looks, `watch` sleeps.
const QUIET: u32 = 100;
/// The most answers kept back for one write of the log.
const TOGETHER: usize = 64;
/// How often a leader looks for what came of statements sent in, for each time
/// it asks the system for new messages.
const LOOKS: u32 = 8;
/// How long a leader looks for the next message before it sleeps, while they
/// come that close together. To sleep and be woken takes as long as many a
/// statement, and on a virtual machine longer.
const NEAR: Duration = Duration::from_micros(30);
/// How long a spare thread stays for the next time.
const SPARE: Duration = Duration::from_secs(10);
/// An answer up to this long goes out at once if the client's socket takes anything.
const SMALL: usize = 2048;
/// Read from a connection at a time.
const PIECE: usize = 16 * 1024;
/// The largest message, as `read_packet` has it.
const LARGEST: usize = 64 << 20;

/// How many messages of a connection say what sort it is.
const SORTED: u32 = 64;

/// How many crews suit a machine with so many processors, how many of them for
/// connections that mostly write, and for how many microseconds their threads
/// look for a turn before they sleep. Reads run side by side, so they do best
/// with a crew for each processor. Writes take turns, and the fewer crews they
/// are on, the more of them share one write of the log. With few processors,
/// one that only looks takes the processor from the one it waits for.
pub fn fitting(processors: usize) -> (usize, usize, u64) {
    (processors.clamp(1, 16), (processors / 2).clamp(1, 8), if processors < 4 { 0 } else { 100 })
}

/// What it takes to serve a connection.
struct Task {
    sess: Session<'static>,
    wire: Wire,
    /// Read and not yet answered: the start of a message, mostly nothing.
    got: Vec<u8>,
    /// Its last answer is made: once that is sent, it is closed.
    over: bool,
    /// Messages answered since it was last looked at, and those that needed
    /// the database to themselves.
    tally: (u32, u32),
    /// It mostly writes.
    writes: bool,
    /// While it is of those that mostly write: one more of them.
    _one: Option<Writer>,
    /// Counted among the connections until this goes.
    _held: Held<'static>,
}

struct Place {
    fd: RawFd,
    /// Not there while a thread serves it.
    task: Mutex<Option<Box<Task>>>,
}

#[derive(Default)]
struct Members {
    conns: HashMap<u64, Arc<Place>>,
    /// Connections that sent something, in the order they were seen.
    ready: VecDeque<u64>,
    /// Connections no longer watched, as they sent more while being served.
    /// Whoever serves them watches them again.
    unwatched: Vec<u64>,
}

struct Crew {
    server: &'static Server,
    spin: Duration,
    poll: poll::Poll,
    members: Mutex<Members>,
    lead: AtomicU64,
    /// Goes up with each connection served: whether the leader gets on.
    beat: AtomicU64,
    /// Threads with nothing to do, and the lead to give one of them.
    spares: Mutex<(usize, Vec<u64>)>,
    called: Condvar,
    /// Answers kept back until the leader has the log written. Not its own:
    /// if it gets stuck at a statement, whoever leads next sends them. One of
    /// them may be what the statement waits for.
    kept: Mutex<Vec<Kept>>,
    /// Answers that wait for the disk, for the teller to send.
    later: Mutex<Vec<Kept>>,
    /// How many were ever put there: the teller looks for more before it sleeps.
    put: AtomicU64,
    rung: Condvar,
    watch: Arc<Watch>,
    all: Arc<All>,
    /// Connections set aside of whose statement something came.
    came: Mutex<VecDeque<(Aside, At)>>,
    /// How many are set aside, those in `came` too.
    aside: AtomicUsize,
}

type At = line::At<Db, Step>;

/// A connection set aside, its statement sent in; what it was answered before
/// that and wasn't sent yet.
struct Aside {
    id: u64,
    place: Arc<Place>,
    task: Box<Task>,
    out: Vec<u8>,
}

/// Where a connection set aside and what came of its statement meet: either
/// can be there first.
struct Meet {
    crew: Arc<Crew>,
    both: Mutex<(Option<Aside>, Option<At>)>,
}

impl Meet {
    fn put(&self, aside: Option<Aside>, at: Option<At>) {
        let mut b = self.both.lock().unwrap_or_else(|e| e.into_inner());
        if aside.is_some() {
            b.0 = aside;
        }
        if at.is_some() {
            b.1 = at;
        }
        if b.0.is_none() || b.1.is_none() {
            return;
        }
        let (Some(aside), Some(at)) = (b.0.take(), b.1.take()) else { unreachable!("looked at above") };
        drop(b);
        self.crew.came().push_back((aside, at));
        // A leader that is about to sleep looks once more after it has said so.
        if self.crew.lead.load(SeqCst) & 1 == 0 {
            self.crew.poll.wake();
        }
    }
}

/// Every crew. Connections that mostly write are on the first `few`, the
/// others on any.
struct All {
    crews: OnceLock<Vec<Arc<Crew>>>,
    few: usize,
    /// How many connections mostly write.
    writers: Arc<AtomicUsize>,
    /// One connection is moved at a time, so that each sees where the last went.
    moving: Mutex<()>,
}

#[derive(Default)]
struct Watch {
    asleep: AtomicBool,
    thread: OnceLock<Thread>,
}

pub struct Crews {
    crews: Vec<Arc<Crew>>,
    next: AtomicU64,
    ids: AtomicU64,
}

/// Answers kept back until the log is written as far as `upto`.
type Owed = Vec<(Arc<Group>, u64)>;

thread_local! {
    /// The crew this thread leads, or led when it began what it is at.
    static LEADS: RefCell<Option<(Arc<Crew>, u64)>> = const { RefCell::new(None) };
    static OWED: RefCell<Owed> = const { RefCell::new(Vec::new()) };
    static TURNS: Cell<u32> = const { Cell::new(0) };
    static KEEPS: Cell<bool> = const { Cell::new(false) };
    /// The crew whose connection this thread serves now, and where one it sets aside is met.
    static SERVES: RefCell<Option<Arc<Crew>>> = const { RefCell::new(None) };
    static MEETS: RefCell<Option<Arc<Meet>>> = const { RefCell::new(None) };
}

/// Whether this thread writes the log after several statements.
pub(super) fn in_crew() -> bool {
    KEEPS.with(Cell::get)
}

/// A statement needs the log written as far as `upto`: noted for the thread's
/// next write, before its client is told. False if this thread doesn't do so.
pub(super) fn owed(group: &Option<Arc<Group>>, upto: u64) -> bool {
    if !in_crew() {
        return false;
    }
    if let Some(g) = group {
        OWED.with_borrow_mut(|o| match o.iter_mut().find(|(have, _)| Arc::ptr_eq(have, g)) {
            Some((_, far)) => *far = upto.max(*far),
            None => o.push((Arc::clone(g), upto)),
        });
    }
    true
}

/// Whether this thread has other connections to go on with (`sender`).
pub(super) fn sends() -> bool {
    SERVES.with_borrow(Option::is_some)
}

/// For a statement to be sent in: where what comes of it goes. None if this
/// thread has no other connections to go on with.
pub(super) fn sender() -> Option<line::To<Db, Step>> {
    let crew = SERVES.with_borrow(Clone::clone)?;
    let meet = Arc::new(Meet { crew, both: Default::default() });
    MEETS.set(Some(Arc::clone(&meet)));
    Some(Box::new(move |at| meet.put(None, Some(at))))
}

/// The statement being run changes something, or needs the database to itself.
pub(super) fn turn() {
    TURNS.with(|t| t.set(t.get().wrapping_add(1)));
}

/// The statement being run must wait for someone, who may be in this crew.
pub(super) fn blocking() {
    if let Some((crew, lead)) = LEADS.with_borrow(Clone::clone) {
        crew.replace(lead);
    }
}

/// Whether to go on with a connection.
#[derive(PartialEq)]
enum Then {
    /// Nothing more from it now.
    Wait,
    /// It is kept back until the log is written.
    Owes,
    /// Its statement was sent in.
    Aside,
    Gone,
}

/// Served, but its client isn't told before the log is written.
struct Kept {
    id: u64,
    place: Arc<Place>,
    task: Box<Task>,
    out: Vec<u8>,
    owed: Owed,
}

impl Crews {
    pub fn new(server: Arc<Server>, count: usize, few: usize, spin: Duration) -> Arc<Crews> {
        // Sessions borrow the server, and here outlive every thread: it stays for good.
        let server: &'static Server = Box::leak(Box::new(server));
        let watch = Arc::new(Watch::default());
        let everyone = Arc::new(All { crews: OnceLock::new(), few: few.clamp(1, count), writers: Default::default(), moving: Mutex::new(()) });
        let crews: Vec<Arc<Crew>> = (0..count)
            .map(|_| {
                Arc::new(Crew {
                    server,
                    spin,
                    poll: poll::Poll::new().expect("a poller"),
                    members: Default::default(),
                    lead: AtomicU64::new(0),
                    beat: AtomicU64::new(0),
                    spares: Default::default(),
                    called: Condvar::new(),
                    kept: Default::default(),
                    later: Default::default(),
                    put: AtomicU64::new(0),
                    rung: Condvar::new(),
                    watch: Arc::clone(&watch),
                    all: Arc::clone(&everyone),
                    came: Default::default(),
                    aside: AtomicUsize::new(0),
                })
            })
            .collect();
        let _ = everyone.crews.set(crews.clone());
        for c in &crews {
            let (c, t) = (Arc::clone(c), Arc::clone(c));
            std::thread::spawn(move || c.work(0));
            std::thread::spawn(move || t.teller());
        }
        let all = crews.clone();
        let t = std::thread::spawn(move || look_after(&all));
        let _ = watch.thread.set(t.thread().clone());
        Arc::new(Crews { crews, next: AtomicU64::new(0), ids: AtomicU64::new(1) })
    }

    /// Log a new connection in, on this thread, and give it to a crew.
    pub fn serve(&self, s: TcpStream) {
        let crew = &self.crews[self.next.fetch_add(1, SeqCst) as usize % self.crews.len()];
        let fd = s.as_raw_fd();
        let Ok(Some((sess, wire, held))) = crew.server.greet(s) else { return };
        let mut task = Box::new(Task { sess, wire, got: Vec::new(), over: false, tally: (0, 0), writes: false, _one: None, _held: held });
        if task.socket().set_nonblocking(true).is_err() {
            return task.sess.close();
        }
        // What came with the login may be read already, with nothing left for
        // the system to tell of.
        let mut out = Vec::new();
        let then = task.serve(&mut out, false);
        if then == Then::Gone {
            return task.sess.close();
        }
        let id = self.ids.fetch_add(1, SeqCst);
        let place = Arc::new(Place { fd, task: Mutex::new(Some(task)) });
        let mut m = crew.members();
        m.conns.insert(id, Arc::clone(&place));
        if crew.poll.add(fd, id).is_err() {
            m.conns.remove(&id);
            drop(m);
            if let Some(mut t) = place.take() {
                t.sess.close();
            }
        }
    }
}

impl Place {
    fn take(&self) -> Option<Box<Task>> {
        self.task.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
    fn put(&self, t: Box<Task>) {
        *self.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
    }
}

impl Task {
    fn socket(&self) -> &TcpStream {
        match &self.wire {
            Wire::Plain(s) => s,
            Wire::Tls(s) => &s.sock,
        }
    }

    /// Answer what has come, until there is no more or an answer has to be
    /// kept back, which is then in `out`. `answered`: something in `out` is
    /// an answer already.
    fn serve(&mut self, out: &mut Vec<u8>, answered: bool) -> Then {
        let mut any = answered;
        loop {
            // Whole messages first: all that are there, as one answer.
            let mut at = 0;
            let mut on = true;
            // Not even one while an answer waits for the log.
            while on && out.len() <= PIECE && OWED.with_borrow(|o| o.is_empty()) {
                match whole(&self.got[at..]) {
                    Err(()) => on = false,
                    Ok(None) => break,
                    Ok(Some((body, len))) => {
                        let turns = TURNS.with(Cell::get);
                        on = self.sess.answer(&body, out);
                        self.tally.0 += 1;
                        self.tally.1 += (TURNS.with(Cell::get) != turns) as u32;
                        at += len;
                        any = true;
                        if self.sess.away() {
                            break;
                        }
                    }
                }
            }
            self.got.drain(..at);
            if self.got.is_empty() && self.got.capacity() > PIECE {
                self.got = Vec::new();
            }
            if self.sess.away() {
                return Then::Aside;
            }
            if OWED.with_borrow(|o| !o.is_empty()) {
                self.over = !on;
                return Then::Owes;
            }
            if !out.is_empty() {
                if self.tell(out).is_err() {
                    return Then::Gone;
                }
                out.clear();
            }
            if !on {
                return Then::Gone;
            }
            // Something was answered: most send no more until they have read it,
            // and the system tells of it if they do.
            if std::mem::take(&mut any) && !self.more() {
                return Then::Wait;
            }
            if matches!(whole(&self.got), Ok(Some(_)) | Err(())) {
                continue;
            }
            match self.read() {
                Ok(true) => {}
                Ok(false) => return Then::Wait,
                Err(_) => return Then::Gone,
            }
        }
    }

    /// Go on with it, set aside until now.
    fn resume(&mut self, at: At, out: &mut Vec<u8>) -> Then {
        self.sess.resume(at, out);
        self.serve(out, true)
    }

    /// Whether it turned out, just now, to be of the other sort.
    fn turned(&mut self) -> bool {
        if self.tally.0 < SORTED {
            return false;
        }
        let (all, turns) = std::mem::take(&mut self.tally);
        let was = self.writes;
        self.writes = mostly_writes(was, all, turns);
        self.writes != was
    }

    /// Whether something is read that the system won't tell of again: whole
    /// messages, or what the encryption has opened and not handed out.
    fn more(&self) -> bool {
        matches!(whole(&self.got), Ok(Some(_)) | Err(())) || matches!(&self.wire, Wire::Tls(s) if !s.conn.wants_read())
    }

    /// Read what there is. False if there is nothing now.
    fn read(&mut self) -> io::Result<bool> {
        PIECES.with_borrow_mut(|b| loop {
            return match self.wire.read(b) {
                Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    self.got.extend_from_slice(&b[..n]);
                    Ok(true)
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
        })
    }

    /// Send all of it, however slowly it is taken: `watch` gives the lead to
    /// another meanwhile.
    fn tell(&mut self, mut out: &[u8]) -> io::Result<()> {
        let fd = self.socket().as_raw_fd();
        while !out.is_empty() {
            match self.wire.write(out) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => out = &out[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => poll::writable(fd)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        loop {
            match self.wire.flush() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => poll::writable(fd)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// How many crews suit so many connections that mostly write, where a commit
/// waits for the disk. The more of them a crew has, the sooner all are told
/// that a sync is done, and the more are back in time for the next.
fn fitting_writers(writers: usize) -> usize {
    writers.div_ceil(16).max(2)
}

/// Counted in a number while it is there.
struct Writer(Arc<AtomicUsize>);

impl Writer {
    fn new(of: &Arc<AtomicUsize>) -> Writer {
        of.fetch_add(1, SeqCst);
        Writer(Arc::clone(of))
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

/// The sort of a connection that was of the sort `was`, and of whose last
/// `all` messages `turns` needed the database to themselves. One in the
/// middle stays as it was, so it isn't sent back and forth.
fn mostly_writes(was: bool, all: u32, turns: u32) -> bool {
    if was { turns * 2 >= all } else { turns * 4 >= all * 3 }
}

/// The first message in `b`, and how many bytes it took. None if it isn't all
/// there yet, an error if it is larger than any may be.
fn whole(b: &[u8]) -> Result<Option<(std::borrow::Cow<'_, [u8]>, usize)>, ()> {
    let (mut at, mut long) = (0, Vec::new());
    loop {
        let Some(h) = b.get(at..at + 4) else { return Ok(None) };
        let len = u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize;
        if long.len() + len > LARGEST {
            return Err(());
        }
        let Some(part) = b.get(at + 4..at + 4 + len) else { return Ok(None) };
        at += 4 + len;
        if len < super::wire::MAX_PAYLOAD {
            if long.is_empty() {
                return Ok(Some((part.into(), at)));
            }
            long.extend_from_slice(part);
            return Ok(Some((long.into(), at)));
        }
        long.extend_from_slice(part);
    }
}

thread_local! {
    static PIECES: RefCell<Vec<u8>> = RefCell::new(vec![0; PIECE]);
}

impl Crew {
    fn members(&self) -> MutexGuard<'_, Members> {
        self.members.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn came(&self) -> MutexGuard<'_, VecDeque<(Aside, At)>> {
        self.came.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kept(&self) -> MutexGuard<'_, Vec<Kept>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Give the lead `lead`, at work now, to another thread. Nothing if the
    /// leader isn't at work, or isn't the leader any more.
    fn replace(self: &Arc<Self>, lead: u64) {
        let next = lead + 1;
        if self.lead.compare_exchange(lead * 2 + 1, next * 2 + 1, SeqCst, SeqCst).is_err() {
            return;
        }
        let mut s = self.spares.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 > s.1.len() {
            s.1.push(next);
            drop(s);
            self.called.notify_one();
            return;
        }
        drop(s);
        let c = Arc::clone(self);
        std::thread::spawn(move || c.work(next));
    }

    /// Wait to be given the lead. None after long enough without.
    fn spare(&self) -> Option<u64> {
        let mut s = self.spares.lock().unwrap_or_else(|e| e.into_inner());
        s.0 += 1;
        loop {
            if let Some(lead) = s.1.pop() {
                s.0 -= 1;
                return Some(lead);
            }
            let (g, r) = self.called.wait_timeout(s, SPARE).unwrap_or_else(|e| e.into_inner());
            s = g;
            if r.timed_out() && s.1.is_empty() {
                s.0 -= 1;
                return None;
            }
        }
    }

    fn work(self: Arc<Self>, lead: u64) {
        KEEPS.set(true);
        line::SPIN.set(self.spin);
        let mut lead = Some(lead);
        while let Some(n) = lead {
            LEADS.set(Some((Arc::clone(&self), n)));
            self.lead_on(n);
            lead = self.spare();
        }
    }

    /// Lead until another does.
    fn lead_on(self: &Arc<Self>, lead: u64) {
        let (idle, busy) = (lead * 2, lead * 2 + 1);
        let mut seen = Vec::new();
        // The last message came soon after the one before it was answered.
        let mut near = false;
        // It has no more than one connection.
        let mut one = true;
        loop {
            // One at a time: whoever is held up at one has the others with it.
            let came = self.came().pop_front();
            let some = came.is_some();
            if let Some((aside, at)) = came {
                self.aside.fetch_sub(1, SeqCst);
                self.beat.fetch_add(1, SeqCst);
                self.resume(aside, at);
            }
            let next = if some { None } else {
                let mut m = self.members();
                one = m.conns.len() <= 1;
                loop {
                    let Some(id) = m.ready.pop_front() else { break None };
                    let Some(place) = m.conns.get(&id).cloned() else { continue };
                    match place.take() {
                        Some(task) => break Some((id, place, task)),
                        // Another thread is at it, and it sent more.
                        None => {
                            if !m.unwatched.contains(&id) {
                                self.poll.remove(place.fd);
                                m.unwatched.push(id);
                            }
                        }
                    }
                }
            };
            let none = next.is_none() && !some;
            if let Some((id, place, task)) = next {
                self.beat.fetch_add(1, SeqCst);
                self.serve(id, place, task);
            }
            // Kept back by this thread, and the lead gone since: the new leader
            // may have looked for answers to send before these were there.
            let leads = self.lead.load(SeqCst) >> 1 == lead;
            let mut kept = {
                let mut k = self.kept();
                if none || !leads || k.len() >= TOGETHER { std::mem::take(&mut *k) } else { Vec::new() }
            };
            if !kept.is_empty() {
                self.beat.fetch_add(1, SeqCst);
                self.settle(&mut kept);
                if self.lead.load(SeqCst) >> 1 != lead {
                    return;
                }
                continue;
            }
            if !leads {
                return;
            }
            if none {
                // What was sent in is nearly always done sooner than a thread
                // could be woken. New messages are answered meanwhile.
                seen.clear();
                let from = std::time::Instant::now();
                let aside = self.aside.load(SeqCst) > 0;
                if aside || near {
                    let found = if aside { self.look(&mut seen) } else { self.look_near(&mut seen, one) };
                    if self.lead.load(SeqCst) >> 1 != lead {
                        // Another leads since, and may be asleep: a call meant
                        // for it can have been taken by this look. What was
                        // seen it is told of too.
                        self.poll.wake();
                        return;
                    }
                    if found {
                        self.members().ready.extend(&seen);
                        continue;
                    }
                }
                // A look can have taken the call that told of these. A call that
                // comes after this ends the sleep.
                if !self.members().ready.is_empty() {
                    continue;
                }
                let _ = self.lead.compare_exchange(busy, idle, SeqCst, SeqCst);
                if self.lead.load(SeqCst) != idle {
                    return;
                }
                seen.clear();
                if self.came().is_empty() {
                    self.poll.wait(&mut seen, true);
                }
                // To be woken takes its time too.
                near = from.elapsed() < NEAR * 2;
                self.lead.store(busy, SeqCst);
                if self.watch.asleep.load(SeqCst) && self.watch.asleep.swap(false, SeqCst) {
                    if let Some(t) = self.watch.thread.get() {
                        t.unpark();
                    }
                }
                self.members().ready.extend(&seen);
            }
        }
    }

    /// Look for the next message for a moment. With `one` client, the processor
    /// is let go in between: it may be that client who needs it.
    fn look_near(&self, seen: &mut Vec<u64>, one: bool) -> bool {
        let from = std::time::Instant::now();
        loop {
            self.poll.wait(seen, false);
            if !seen.is_empty() || !self.came().is_empty() {
                return true;
            }
            if from.elapsed() >= NEAR.min(self.spin) {
                return false;
            }
            if one {
                std::thread::yield_now();
            } else {
                (0..4).for_each(|_| std::hint::spin_loop());
            }
        }
    }

    /// Look for something to do for a moment. False if there was nothing.
    fn look(&self, seen: &mut Vec<u64>) -> bool {
        let from = std::time::Instant::now();
        while from.elapsed() < self.spin {
            for _ in 0..LOOKS {
                if !self.came().is_empty() {
                    return true;
                }
                (0..16).for_each(|_| std::hint::spin_loop());
            }
            self.poll.wait(seen, false);
            if !seen.is_empty() {
                return true;
            }
        }
        false
    }

    /// Answer one connection.
    fn serve(self: &Arc<Self>, id: u64, place: Arc<Place>, task: Box<Task>) {
        self.attend(id, place, task, Vec::new(), |task, out| task.serve(out, false));
    }

    /// Go on with one that was set aside.
    fn resume(self: &Arc<Self>, a: Aside, at: At) {
        self.attend(a.id, a.place, a.task, a.out, |task, out| task.resume(at, out));
    }

    fn attend(self: &Arc<Self>, id: u64, place: Arc<Place>, mut task: Box<Task>, mut out: Vec<u8>, how: impl FnOnce(&mut Task, &mut Vec<u8>) -> Then) {
        OWED.with_borrow_mut(Vec::clear);
        SERVES.set(Some(Arc::clone(self)));
        // A statement that panics takes its own connection with it, and no other.
        let then = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| how(&mut task, &mut out))).unwrap_or(Then::Gone);
        SERVES.set(None);
        let (owed, meet) = (OWED.take(), MEETS.take());
        match then {
            Then::Aside => {
                debug_assert!(owed.is_empty(), "what waits for the log is sent before the next statement runs");
                self.aside.fetch_add(1, SeqCst);
                meet.expect("made as it was sent in").put(Some(Aside { id, place, task, out }), None);
            }
            Then::Owes => self.kept().push(Kept { id, place, task, out, owed }),
            Then::Wait if task.turned() => self.sort(id, &place, task, false),
            Then::Wait => self.back(id, &place, task, false),
            Then::Gone => self.gone(id, &place, task),
        }
    }

    /// Have the log written once for all that wait for it, and tell them.
    fn settle(self: &Arc<Self>, kept: &mut Vec<Kept>) {
        let mut far: Owed = Vec::new();
        for (g, upto) in kept.iter().flat_map(|k| &k.owed) {
            match far.iter_mut().find(|(have, _)| Arc::ptr_eq(have, g)) {
                Some((_, f)) => *f = (*f).max(*upto),
                None => far.push((Arc::clone(g), *upto)),
            }
        }
        // The disk takes longer than most statements: the crew's other clients,
        // if it has any, are served meanwhile.
        if far.iter().any(|(g, upto)| g.slow(*upto)) && self.members().conns.len() > kept.len() {
            self.later.lock().unwrap_or_else(|e| e.into_inner()).append(kept);
            self.put.fetch_add(1, SeqCst);
            self.rung.notify_one();
            return;
        }
        self.tell(kept, &far, false);
    }

    /// Waits for the disk and tells the clients that wait for it.
    fn teller(self: Arc<Self>) {
        let mut seen = 0;
        loop {
            let from = std::time::Instant::now();
            while self.put.load(SeqCst) == seen && from.elapsed() < self.spin {
                std::hint::spin_loop();
            }
            let mut kept = {
                let mut l = self.later.lock().unwrap_or_else(|e| e.into_inner());
                while l.is_empty() {
                    l = self.rung.wait(l).unwrap_or_else(|e| e.into_inner());
                }
                seen = self.put.load(SeqCst);
                std::mem::take(&mut *l)
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.tell(&mut kept, &[], true)));
        }
    }

    /// Wait for the log, then tell each. With `apart`, a client that doesn't
    /// take its answer now gets a thread of its own, and holds up no other.
    fn tell(self: &Arc<Self>, kept: &mut Vec<Kept>, far: &[(Arc<Group>, u64)], apart: bool) {
        for (g, upto) in far {
            // Each asks for its own below, and hears if this failed.
            let _ = g.wait(*upto);
        }
        for mut k in kept.drain(..) {
            for (g, upto) in &k.owed {
                if let Err(e) = g.wait(*upto) {
                    k.out.clear();
                    super::packet(&mut k.out, &mut 1, &super::err(1105, "HY000", &format!("the change is made but may not be on disk: {e}. Restart the server")));
                    break;
                }
            }
            if apart && (k.out.len() > SMALL || !poll::takes(k.place.fd)) {
                let c = Arc::clone(self);
                std::thread::spawn(move || c.told(k));
            } else {
                self.told(k);
            }
        }
    }

    fn told(&self, mut k: Kept) {
        if k.task.tell(&k.out).is_err() || k.task.over {
            self.gone(k.id, &k.place, k.task);
        } else {
            let more = k.task.more();
            if k.task.turned() {
                self.sort(k.id, &k.place, k.task, more);
            } else {
                self.back(k.id, &k.place, k.task, more);
            }
        }
    }

    /// Give a connection that turned out to be of the other sort to the crew
    /// with the fewest connections among those for its sort.
    fn sort(&self, id: u64, place: &Arc<Place>, mut task: Box<Task>, more: bool) {
        let _one = self.all.moving.lock().unwrap_or_else(|e| e.into_inner());
        let crews = self.all.crews.get().map_or(&[][..], |c| c);
        task._one = task.writes.then(|| Writer::new(&self.all.writers));
        let few = if self.server.waits_for_disk() { fitting_writers(self.all.writers.load(SeqCst)).min(self.all.few) } else { self.all.few };
        let fit = if task.writes { &crews[..few.min(crews.len())] } else { crews };
        let many = |c: &Crew| c.members().conns.len();
        let here = fit.iter().any(|c| std::ptr::eq(&**c, self));
        let to = fit.iter().min_by_key(|c| many(c)).filter(|c| !here || many(c) + 1 < many(self));
        let Some(to) = to else { return self.back(id, place, task, more) };
        self.leave(id, place);
        place.put(task);
        let mut m = to.members();
        m.conns.insert(id, Arc::clone(place));
        // What it sent meanwhile the system tells of once it is asked.
        if to.poll.add(place.fd, id).is_err() {
            m.conns.remove(&id);
            drop(m);
            if let Some(mut t) = place.take() {
                t.sess.close();
            }
            return;
        }
        if more {
            m.ready.push_back(id);
            drop(m);
            to.poll.wake();
        }
    }

    /// It is none of this crew's connections any more.
    fn leave(&self, id: u64, place: &Place) {
        let mut m = self.members();
        m.conns.remove(&id);
        match m.unwatched.iter().position(|x| *x == id) {
            Some(i) => drop(m.unwatched.swap_remove(i)),
            None => self.poll.remove(place.fd),
        }
    }

    /// Done with a connection for now; `more` if it may have a message that
    /// is read already.
    fn back(&self, id: u64, place: &Place, task: Box<Task>, more: bool) {
        place.put(task);
        // Whoever else found it gone noted that with the members in hand: what
        // was noted before is seen here, and what comes after finds the task.
        // The leader looks too: one that led before it can still be at work.
        let mut m = self.members();
        if let Some(i) = m.unwatched.iter().position(|x| *x == id) {
            m.unwatched.swap_remove(i);
            if m.conns.contains_key(&id) {
                let _ = self.poll.add(place.fd, id);
            }
        }
        if more {
            m.ready.push_back(id);
            drop(m);
            if !LEADS.with_borrow(|l| l.as_ref().is_some_and(|(_, n)| self.lead.load(SeqCst) >> 1 == *n)) {
                self.poll.wake();
            }
        }
    }

    fn gone(&self, id: u64, place: &Place, mut task: Box<Task>) {
        self.leave(id, place);
        // What it began is rolled back; a panic in that is its own too.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.sess.close()));
        OWED.with_borrow_mut(Vec::clear);
    }
}

/// Give the lead of a crew whose leader is long at one connection to another
/// thread. Sleeps while no crew has anything to do.
fn look_after(crews: &[Arc<Crew>]) {
    let mut last = vec![(0, 0); crews.len()];
    let mut quiet = 0;
    loop {
        std::thread::sleep(LONG);
        let mut still = true;
        for (c, l) in crews.iter().zip(&mut last) {
            let now = (c.lead.load(SeqCst), c.beat.load(SeqCst));
            if now.0 & 1 == 1 && now == *l {
                c.replace(now.0 >> 1);
            }
            still &= now.0 & 1 == 0 && now == *l;
            *l = now;
        }
        quiet = if still { quiet + 1 } else { 0 };
        if quiet >= QUIET {
            let w = &crews[0].watch;
            w.asleep.store(true, SeqCst);
            // One that began before that was set wakes no one: seen here.
            if crews.iter().all(|c| c.lead.load(SeqCst) & 1 == 0) {
                while w.asleep.load(SeqCst) {
                    std::thread::park();
                }
            }
            w.asleep.store(false, SeqCst);
            quiet = 0;
        }
    }
}

/// What the system offers for asking about many connections at once.
#[cfg(target_os = "linux")]
mod poll {
    use std::io;
    use std::os::fd::RawFd;

    // As the kernel has it: packed on x86-64, and only there.
    #[repr(C)]
    #[cfg_attr(target_arch = "x86_64", repr(packed))]
    #[derive(Clone, Copy)]
    struct Event {
        events: u32,
        data: u64,
    }
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(ep: i32, op: i32, fd: i32, ev: *mut Event) -> i32;
        fn epoll_wait(ep: i32, evs: *mut Event, max: i32, ms: i32) -> i32;
        fn eventfd(start: u32, flags: i32) -> i32;
        fn write(fd: i32, b: *const u8, n: usize) -> isize;
        fn read(fd: i32, b: *mut u8, n: usize) -> isize;
        fn poll(p: *mut PollFd, n: u64, ms: i32) -> i32;
    }
    const CLOEXEC: i32 = 0o2000000;
    const NONBLOCK: i32 = 0o4000;
    const ADD: i32 = 1;
    const DEL: i32 = 2;

    pub struct Poll {
        ep: i32,
        bell: i32,
    }

    impl Poll {
        pub fn new() -> io::Result<Poll> {
            // SAFETY: plain calls that make descriptors, kept as long as the process.
            let (ep, bell) = unsafe { (epoll_create1(CLOEXEC), eventfd(0, CLOEXEC | NONBLOCK)) };
            if ep < 0 || bell < 0 {
                return Err(io::Error::last_os_error());
            }
            let p = Poll { ep, bell };
            p.add(bell, 0)?;
            Ok(p)
        }
        pub fn add(&self, fd: RawFd, id: u64) -> io::Result<()> {
            let mut e = Event { events: 1, data: id };
            // SAFETY: `e` lives through the call.
            if unsafe { epoll_ctl(self.ep, ADD, fd, &mut e) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
        pub fn remove(&self, fd: RawFd) {
            let mut e = Event { events: 0, data: 0 };
            // SAFETY: as above.
            unsafe { epoll_ctl(self.ep, DEL, fd, &mut e) };
        }
        /// The connections that sent something: waits for one if told to.
        pub fn wait(&self, out: &mut Vec<u64>, sleep: bool) {
            let mut evs = [Event { events: 0, data: 0 }; 256];
            // SAFETY: room for as many as are asked for.
            let n = unsafe { epoll_wait(self.ep, evs.as_mut_ptr(), evs.len() as i32, if sleep { -1 } else { 0 }) };
            for e in evs.iter().take(n.max(0) as usize) {
                if e.data == 0 {
                    let mut b = [0u8; 8];
                    // SAFETY: eight bytes, as an eventfd gives.
                    unsafe { read(self.bell, b.as_mut_ptr(), 8) };
                } else {
                    out.push(e.data);
                }
            }
        }
        /// Have `wait` return.
        pub fn wake(&self) {
            // SAFETY: eight bytes, as an eventfd takes.
            unsafe { write(self.bell, 1u64.to_ne_bytes().as_ptr(), 8) };
        }
    }

    /// Whether `fd` takes something now.
    pub fn takes(fd: RawFd) -> bool {
        let mut p = PollFd { fd, events: 4, revents: 0 };
        // SAFETY: one entry, as said.
        unsafe { poll(&mut p, 1, 0) > 0 }
    }

    pub fn writable(fd: RawFd) -> io::Result<()> {
        let mut p = PollFd { fd, events: 4, revents: 0 };
        // SAFETY: one entry, as said.
        if unsafe { poll(&mut p, 1, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod poll {
    use std::io;
    use std::os::fd::RawFd;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Event {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: isize,
        udata: usize,
    }
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn kqueue() -> i32;
        fn kevent(kq: i32, change: *const Event, n: i32, evs: *mut Event, max: i32, t: *const u8) -> i32;
        fn poll(p: *mut PollFd, n: u32, ms: i32) -> i32;
    }
    const READ: i16 = -1;
    const USER: i16 = -10;

    pub struct Poll {
        kq: i32,
    }

    impl Poll {
        pub fn new() -> io::Result<Poll> {
            // SAFETY: makes a descriptor, kept as long as the process.
            let kq = unsafe { kqueue() };
            if kq < 0 {
                return Err(io::Error::last_os_error());
            }
            let p = Poll { kq };
            // Added, and cleared each time it is seen.
            p.change(Event { ident: 0, filter: USER, flags: 0x1 | 0x20, fflags: 0, data: 0, udata: 0 })?;
            Ok(p)
        }
        fn change(&self, e: Event) -> io::Result<()> {
            // SAFETY: one change, no room for events, no time given.
            if unsafe { kevent(self.kq, &e, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }
        pub fn add(&self, fd: RawFd, id: u64) -> io::Result<()> {
            self.change(Event { ident: fd as usize, filter: READ, flags: 0x1, fflags: 0, data: 0, udata: id as usize })
        }
        pub fn remove(&self, fd: RawFd) {
            let _ = self.change(Event { ident: fd as usize, filter: READ, flags: 0x2, fflags: 0, data: 0, udata: 0 });
        }
        /// The connections that sent something: waits for one if told to.
        pub fn wait(&self, out: &mut Vec<u64>, sleep: bool) {
            // No seconds and no nanoseconds.
            let now = [0i64; 2];
            let mut evs = [Event { ident: 0, filter: 0, flags: 0, fflags: 0, data: 0, udata: 0 }; 256];
            // SAFETY: room for as many as are asked for.
            let n = unsafe { kevent(self.kq, std::ptr::null(), 0, evs.as_mut_ptr(), evs.len() as i32, if sleep { std::ptr::null() } else { now.as_ptr().cast() }) };
            out.extend(evs.iter().take(n.max(0) as usize).filter(|e| e.filter == READ).map(|e| e.udata as u64));
        }
        /// Have `wait` return.
        pub fn wake(&self) {
            let _ = self.change(Event { ident: 0, filter: USER, flags: 0, fflags: 0x0100_0000, data: 0, udata: 0 });
        }
    }

    /// Whether `fd` takes something now.
    pub fn takes(fd: RawFd) -> bool {
        let mut p = PollFd { fd, events: 4, revents: 0 };
        // SAFETY: one entry, as said.
        unsafe { poll(&mut p, 1, 0) > 0 }
    }

    pub fn writable(fd: RawFd) -> io::Result<()> {
        let mut p = PollFd { fd, events: 4, revents: 0 };
        // SAFETY: one entry, as said.
        if unsafe { poll(&mut p, 1, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    struct Client(TcpStream);

    /// One client that fails would leave the others waiting for it for good.
    struct Fails;

    impl Drop for Fails {
        fn drop(&mut self) {
            if std::thread::panicking() {
                std::process::exit(101);
            }
        }
    }

    impl Client {
        fn new(port: u16) -> Client {
            let mut c = Client(TcpStream::connect(("127.0.0.1", port)).unwrap());
            c.0.set_nodelay(true).unwrap();
            c.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            c.packet();
            let mut l = vec![0u8; 32];
            l[..4].copy_from_slice(&(0x200u32 | 0x2000 | 0x8000 | 0x80000).to_le_bytes());
            l[7] = 1;
            l[8] = 45;
            l.extend(b"root\0\0caching_sha2_password\0");
            c.0.write_all(&[&[l.len() as u8, 0, 0, 1], &l[..]].concat()).unwrap();
            while c.packet()[0] != 0 {}
            c
        }

        fn packet(&mut self) -> Vec<u8> {
            let mut h = [0; 4];
            self.0.read_exact(&mut h).expect("an answer");
            let mut b = vec![0; u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize];
            self.0.read_exact(&mut b).unwrap();
            b
        }

        /// Sent all at once.
        fn send(&mut self, l: &[String]) {
            let b: Vec<u8> = l.iter().flat_map(|q| [&[q.len() as u8 + 1, 0, 0, 0, 3], q.as_bytes()].concat()).collect();
            self.0.write_all(&b).unwrap();
        }

        fn number(&mut self) -> String {
            let l: Vec<Vec<u8>> = (0..5).map(|_| self.packet()).collect();
            String::from_utf8_lossy(&l[3][1..]).into_owned()
        }
    }

    /// Clients that turn from writing to reading and back, 1 to 5 messages at
    /// once: each answer comes, in order, and sees the client's last change.
    /// Those that write end on the first crews and those that read on all,
    /// spread out evenly.
    #[test]
    fn connections_go_where_their_sort_does_best() {
        const CLIENTS: usize = 20;
        // With a file, the answers to changes are kept back until it is written.
        let dir = std::env::temp_dir().join(format!("beenga-crews-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut server = Server::new(crate::db::Db::open(&dir.join("data"), crate::log::Flush::System).unwrap().0, None, None);
        assert!(server.group_commit());
        let server = Arc::new(server);
        let crews = Crews::new(server, 5, 2, Duration::from_micros(50));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let c = Arc::clone(&crews);
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let c = Arc::clone(&c);
                std::thread::spawn(move || c.serve(s));
            }
        });
        let mut a = Client::new(port);
        a.send(&["CREATE TABLE t (n INT NOT NULL)".into()]);
        a.packet();
        for _ in 0..=CLIENTS {
            a.send(&["INSERT INTO t (n) VALUES (0)".into()]);
            a.packet();
        }
        drop(a);
        // Alone, with 100 changes sent at once: half way it goes to a crew
        // where nothing else happens, with messages that are read already. Its
        // leader may be looking, asleep or in between, so many times.
        for i in 0..60 {
            let mut c = Client::new(port);
            c.0.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.send(&vec![format!("UPDATE t SET n = n + 1 WHERE id = {}", CLIENTS + 1); 100]);
            (0..100).for_each(|_| assert_eq!(c.packet()[0], 0, "{i}"));
        }
        let from = std::time::Instant::now();
        while crews.crews.iter().any(|c| !c.members().conns.is_empty()) {
            assert!(from.elapsed() < Duration::from_secs(10), "one that went is still there");
            std::thread::yield_now();
        }
        let (done, on) = (Barrier::new(CLIENTS + 1), Barrier::new(CLIENTS + 1));
        let mut seen: Vec<Vec<usize>> = Vec::new();
        std::thread::scope(|s| {
            for me in 1..=CLIENTS {
                let (done, on) = (&done, &on);
                s.spawn(move || {
                    let _fails = Fails;
                    let mut c = Client::new(port);
                    let mut n = 0;
                    for phase in 0..6 {
                        for i in 0..150 {
                            let many = 1 + (i + me) % 5;
                            if phase % 2 == 0 {
                                c.send(&vec![format!("UPDATE t SET n = n + 1 WHERE id = {me}"); many]);
                                n += many;
                                (0..many).for_each(|_| assert_eq!(c.packet()[0], 0));
                            } else {
                                c.send(&vec![format!("SELECT n FROM t WHERE id = {me}"); many]);
                                (0..many).for_each(|_| assert_eq!(c.number(), n.to_string()));
                            }
                        }
                        done.wait();
                        on.wait();
                    }
                });
            }
            for _ in 0..6 {
                done.wait();
                seen.push(crews.crews.iter().map(|c| c.members().conns.len()).collect());
                on.wait();
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
        for (phase, many) in seen.iter().enumerate() {
            assert_eq!(many.iter().sum::<usize>(), CLIENTS, "{many:?}");
            if phase % 2 == 0 {
                assert!(many[2..] == [0, 0, 0] && many[0].abs_diff(many[1]) <= 2, "writing: {many:?}");
            } else {
                assert!(many.iter().all(|n| (2..=6).contains(n)), "reading: {many:?}");
            }
        }
    }

    /// A crew with no threads: a test does what they would.
    fn bare(server: &'static Server, all: &Arc<All>, lead: u64, spin: Duration) -> Arc<Crew> {
        Arc::new(Crew {
            server,
            spin,
            poll: poll::Poll::new().unwrap(),
            members: Default::default(),
            lead: AtomicU64::new(lead),
            beat: AtomicU64::new(0),
            spares: Default::default(),
            called: Condvar::new(),
            kept: Default::default(),
            later: Default::default(),
            put: AtomicU64::new(0),
            rung: Condvar::new(),
            watch: Default::default(),
            all: Arc::clone(all),
            came: Default::default(),
            aside: AtomicUsize::new(0),
        })
    }

    fn for_good() -> &'static Server {
        Box::leak(Box::new(Arc::new(Server::new(crate::db::Db::in_memory(), None, None))))
    }

    /// A call that a thread hears while it looks, having lost the lead, is
    /// heard by whoever leads now, who may be asleep already.
    #[test]
    fn a_call_heard_without_the_lead_is_passed_on() {
        let all = Arc::new(All { crews: OnceLock::new(), few: 1, writers: Default::default(), moving: Mutex::new(()) });
        let crew = bare(for_good(), &all, 7 * 2 + 1, Duration::from_millis(500));
        // Something is away, so it looks before it sleeps.
        crew.aside.store(1, SeqCst);
        let c = Arc::clone(&crew);
        let old = std::thread::spawn(move || c.lead_on(7));
        std::thread::sleep(Duration::from_millis(100));
        crew.lead.store(8 * 2, SeqCst);
        crew.poll.wake();
        old.join().unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let c = Arc::clone(&crew);
        std::thread::spawn(move || {
            c.poll.wait(&mut Vec::new(), true);
            let _ = tell.send(());
        });
        told.recv_timeout(Duration::from_secs(10)).expect("the one who leads now sleeps on");
    }

    /// What a connection sends after it moved, its new crew hears of, and the
    /// old one doesn't: it would be woken for nothing, over and over.
    #[test]
    fn one_that_moved_is_heard_by_its_new_crew_alone() {
        let server = for_good();
        let all = Arc::new(All { crews: OnceLock::new(), few: 1, writers: Default::default(), moving: Mutex::new(()) });
        let crews = [bare(server, &all, 1, Duration::ZERO), bare(server, &all, 1, Duration::ZERO)];
        assert!(all.crews.set(crews.to_vec()).is_ok());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = std::thread::spawn(move || Client::new(port));
        let s = listener.accept().unwrap().0;
        let fd = s.as_raw_fd();
        let Ok(Some((sess, wire, held))) = server.greet(s) else { panic!("no login") };
        let mut client = client.join().unwrap();
        // It is in the second crew and mostly writes, which is the first's work.
        let task = Box::new(Task { sess, wire, got: Vec::new(), over: false, tally: (0, 0), writes: true, _one: None, _held: held });
        let place = Arc::new(Place { fd, task: Mutex::new(None) });
        crews[1].members().conns.insert(5, Arc::clone(&place));
        crews[1].poll.add(fd, 5).unwrap();
        crews[1].sort(5, &place, task, false);
        client.send(&["SELECT 1".into()]);
        std::thread::sleep(Duration::from_millis(200));
        let heard = |c: &Crew| {
            let mut l = Vec::new();
            c.poll.wait(&mut l, false);
            (l, c.members().conns.contains_key(&5))
        };
        assert_eq!((heard(&crews[0]), heard(&crews[1])), ((vec![5], true), (vec![], false)));
    }

    /// A leader that looks for what was sent in for so long that others take
    /// the lead from it, over and over: everyone is still answered, each time.
    /// (On Linux it once wasn't: two who looked at the same time saw the same
    /// client, and the second had it watched no more.)
    #[test]
    fn no_one_is_forgotten_when_the_lead_is_lost_while_looking() {
        const CLIENTS: usize = 48;
        let server = Arc::new(Server::new(crate::db::Db::in_memory(), None, None));
        let crews = Crews::new(server, 4, 4, LONG * 5);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let c = Arc::clone(&crews);
                std::thread::spawn(move || c.serve(s));
            }
        });
        let mut a = Client::new(port);
        a.send(&["CREATE TABLE t (n INT NOT NULL)".into()]);
        a.packet();
        for _ in 0..CLIENTS {
            a.send(&["INSERT INTO t (n) VALUES (0)".into()]);
            a.packet();
        }
        std::thread::scope(|s| {
            for me in 1..=CLIENTS {
                s.spawn(move || {
                    let _fails = Fails;
                    let mut c = Client::new(port);
                    c.0.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                    for i in 1..=1500 {
                        c.send(&[format!("UPDATE t SET n = n + 1 WHERE id = {me}")]);
                        assert_eq!(c.packet()[0], 0);
                        if i % 100 == 0 {
                            c.send(&[format!("SELECT n FROM t WHERE id = {me}")]);
                            assert_eq!(c.number(), i.to_string());
                        }
                    }
                });
            }
        });
    }

    /// Where commits wait for the disk, those who write are on few crews, and on
    /// more the more there are of them. They are counted only while they write
    /// and are there.
    #[test]
    fn those_who_write_are_on_as_many_crews_as_suit_them() {
        assert_eq!([0, 1, 8, 32, 33, 64, 128].map(fitting_writers), [2, 2, 2, 2, 3, 4, 8]);
        let dir = std::env::temp_dir().join(format!("beenga-fitting-{}", std::process::id()));
        for (flush, most) in [(crate::log::Flush::System, 2), (crate::log::Flush::Never, 4)] {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let disk = crate::log::Disk::open(&dir.join("data"), flush).unwrap();
            let mut server = Server::new(crate::db::Db::open_on(Box::new(disk)).unwrap().0, None, None);
            assert!(server.group_commit());
            let crews = Crews::new(Arc::new(server), 8, 4, Duration::ZERO);
            let all = Arc::clone(&crews.crews[0].all);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            {
                let c = Arc::clone(&crews);
                std::thread::spawn(move || {
                    for s in listener.incoming().flatten() {
                        c.serve(s);
                    }
                });
            }
            let mut a = Client::new(port);
            a.send(&["CREATE TABLE t (n INT NOT NULL)".into()]);
            a.packet();
            let mut clients: Vec<Client> = (0..16).map(|_| Client::new(port)).collect();
            let ask = |clients: &mut [Client], q: &str| {
                for _ in 0..3 * SORTED {
                    for c in clients.iter_mut() {
                        c.send(&[q.into()]);
                        assert_eq!(c.packet()[0], 0, "{q}");
                    }
                }
            };
            ask(&mut clients, "INSERT INTO t (n) VALUES (1)");
            assert_eq!(all.writers.load(SeqCst), 16);
            let on = crews.crews.iter().filter(|c| c.members().conns.len() > 1).count();
            assert_eq!(on, most, "{flush:?}");
            drop(clients);
            let from = std::time::Instant::now();
            while all.writers.load(SeqCst) > 0 {
                assert!(from.elapsed().as_secs() < 20, "still counted: {}", all.writers.load(SeqCst));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One that does some of each stays where it is.
    #[test]
    fn one_in_the_middle_is_not_sent_back_and_forth() {
        for turns in 0..=SORTED {
            let (reads, writes) = (mostly_writes(false, SORTED, turns), mostly_writes(true, SORTED, turns));
            assert_eq!(mostly_writes(reads, SORTED, turns), reads, "{turns}");
            assert_eq!(mostly_writes(writes, SORTED, turns), writes, "{turns}");
        }
        // BEGIN, four changes and COMMIT; ten reads among them; reads only.
        assert!(mostly_writes(false, 64, 64) && !mostly_writes(false, 64, 20) && !mostly_writes(true, 64, 20) && !mostly_writes(true, 64, 0));
        assert!(mostly_writes(true, 64, 40) && !mostly_writes(false, 64, 40), "the middle");
    }
}
