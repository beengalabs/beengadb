//! A standby server beside the one it follows, in one process and
//! over real connections. It was also run with two programs,
//! killed, and with accounts and encryption.
#![cfg(all(unix, feature = "server"))]

use beenga_engine::base::{fold, put_in_place, Look};
use beenga_engine::db::{Db, Paging};
use beenga_engine::log::Disk;
use beenga_engine::server::standby::Leader;
use beenga_engine::server::{Server, Store};
use beenga_engine::Flush;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Folders(PathBuf);

/// With a page file, and a cut at every checkpoint.
fn open_file(data: &Path) -> Result<Db, String> {
    let beside = |end: &str| PathBuf::from(format!("{}{end}", data.display()));
    Db::open_paged(Paging { every: 0, part: 1, base: Some(beside(".base")), ..Paging::new(beside(".pages")) }, |_| Ok(Box::new(Disk::open(data, Flush::System)?))).map(|x| x.0).map_err(|e| e.to_string())
}

impl Store for Folders {
    fn names(&self) -> Vec<String> {
        std::fs::read_dir(&self.0).unwrap().flatten().filter(|e| e.path().join("data").is_file()).map(|e| e.file_name().into_string().unwrap()).collect()
    }
    fn open(&self, name: &str, create: bool) -> Result<Option<Db>, String> {
        let data = self.0.join(name).join("data");
        if !create && !data.is_file() {
            return Ok(None);
        }
        std::fs::create_dir_all(self.0.join(name)).map_err(|e| e.to_string())?;
        open_file(&data).map(Some)
    }
    fn remove(&self, name: &str) -> Result<(), String> {
        std::fs::remove_dir_all(self.0.join(name)).map_err(|e| e.to_string())
    }
    fn put_aside(&self, name: &str) -> Result<(), String> {
        let to = self.0.with_extension("aside");
        std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
        std::fs::rename(self.0.join(name), (1..).map(|i| to.join(format!("{name}.{i}"))).find(|p| !p.exists()).unwrap()).map_err(|e| e.to_string())
    }
    fn coming(&self) -> Result<(PathBuf, Look), String> {
        let to = self.0.with_extension("coming");
        let _ = std::fs::remove_dir_all(&to);
        std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
        Ok((to, Look(None)))
    }
    fn install(&self, place: &Path, name: Option<&str>) -> Result<(), String> {
        let Some(n) = name else {
            let aside = (1..).map(|i| self.0.with_extension(format!("main{i}"))).find(|p| !p.exists()).unwrap();
            return put_in_place(&self.0.with_file_name("main"), place, &aside).map_err(|e| e.to_string());
        };
        self.put_aside(n)?;
        std::fs::rename(place, self.0.join(n)).map_err(|e| e.to_string())
    }
    fn open_main(&self) -> Result<Db, String> {
        open_file(&self.0.with_file_name("main"))
    }
}

struct Client(TcpStream);

impl Client {
    fn packet(&mut self) -> Vec<u8> {
        let mut h = [0; 4];
        self.0.read_exact(&mut h).unwrap();
        let mut b = vec![0; u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize];
        self.0.read_exact(&mut b).unwrap();
        b
    }
    fn say(&mut self, seq: u8, b: &[u8]) {
        let mut out = (b.len() as u32).to_le_bytes()[..3].to_vec();
        out.push(seq);
        out.extend(b);
        self.0.write_all(&out).unwrap();
    }
    fn new(port: u16) -> Client {
        let mut c = Client(TcpStream::connect(("127.0.0.1", port)).unwrap());
        c.packet();
        let mut b = (0x200u32 | 0x8000 | 0x80000).to_le_bytes().to_vec();
        b.extend([0; 28]);
        b.extend(b"root\0\0");
        c.say(1, &b);
        assert_eq!(c.packet()[0], 0);
        c
    }
    /// The rows, their values with a space between; or the error.
    fn run(&mut self, sql: &str) -> Result<Vec<String>, String> {
        self.say(0, &[&[3], sql.as_bytes()].concat());
        let b = self.packet();
        match b[0] {
            0 => return Ok(vec![]),
            0xff => return Err(format!("{} {}", u16::from_le_bytes([b[1], b[2]]), String::from_utf8_lossy(&b[9..]))),
            _ => {}
        }
        for _ in 0..=b[0] {
            self.packet();
        }
        let mut rows = Vec::new();
        loop {
            let b = self.packet();
            if b[0] == 0xfe && b.len() < 9 {
                return Ok(rows);
            }
            let (mut at, mut row) = (0, Vec::new());
            while at < b.len() {
                let (n, from) = match b[at] {
                    0xfb => (0, at + 1),
                    0xfc => (u16::from_le_bytes([b[at + 1], b[at + 2]]) as usize, at + 3),
                    n => (n as usize, at + 1),
                };
                row.push(String::from_utf8_lossy(&b[from..from + n]).to_string());
                at = from + n;
            }
            rows.push(row.join(" "));
        }
    }
    fn ok(&mut self, sql: &str) -> Vec<String> {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
}

struct Home(PathBuf);
impl Home {
    fn new(name: &str) -> Home {
        let d = std::env::temp_dir().join(format!("beenga-standby-{name}-{}", std::process::id()));
        for d in [d.clone(), d.with_extension("aside")] {
            let _ = std::fs::remove_dir_all(d);
        }
        std::fs::create_dir_all(d.join("dbs")).unwrap();
        Home(d)
    }
    fn dbs(&self) -> PathBuf {
        self.0.join("dbs")
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A server on the files of a home; following the one at `port`, if given.
fn serve(h: &Path, port: Option<u16>) -> (Arc<Server>, u16) {
    let mut server = Server::new(open_file(&h.join("main")).unwrap(), None, None);
    server.store = Some(Box::new(Folders(h.join("dbs"))));
    assert!(server.group_commit());
    // "localhost" has two addresses on most machines, and this one listens on one.
    let follows = port.is_some_and(|port| server.stand_by(Leader { host: "localhost".into(), port, user: "root".into(), password: String::new(), tls: None, marker: h.join("took-over") }));
    let server = Arc::new(server);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap().port();
    let s = Arc::clone(&server);
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let s = s.clone();
            std::thread::spawn(move || drop(s.serve(c)));
        }
    });
    if follows {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.follow());
    }
    (server, at)
}

/// Until it gives what is wanted, or 20 seconds have gone.
fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_standby_follows_refuses_writes_and_takes_over() {
    let (h, g) = (Home::new("a"), Home::new("b"));
    let (_a, pa) = serve(&h.0, None);
    let mut a = Client::new(pa);
    for q in ["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1), (2)", "CREATE DATABASE shop", "CREATE DATABASE brief", "USE shop", "CREATE TABLE s (n INT NOT NULL)", "INSERT INTO s (n) VALUES (5)", "USE brief", "CREATE TABLE b (n INT NOT NULL)", "USE beenga"] {
        a.ok(q);
    }
    let (b_server, pb) = serve(&g.0, Some(pa));
    let mut b = Client::new(pb);
    let there = |b: &mut Client, db: &str, q: &str, want: &str| {
        until(&format!("{db}: {q}: {want}"), || {
            let r = b.run(&format!("USE {db}")).and_then(|_| b.run(q));
            let _ = b.run("USE beenga");
            r.is_ok_and(|r| r == [want])
        })
    };
    there(&mut b, "beenga", "SELECT SUM(n), COUNT(*) FROM t", "3 2");
    there(&mut b, "shop", "SELECT SUM(n) FROM s", "5");
    there(&mut b, "brief", "SELECT COUNT(*) FROM b", "0");

    // Nothing is changed but by the one it follows, whichever way it is tried.
    b.ok("USE shop");
    for q in [
        "INSERT INTO s (n) VALUES (9)", "UPDATE s SET n = 9 WHERE id = 1", "UPDATE s SET n = n + 1", "DELETE FROM s WHERE id = 1", "DELETE FROM s", "TRUNCATE TABLE s", "CREATE TABLE x (n INT)", "DROP TABLE s", "ALTER TABLE s ADD COLUMN m INT", "CREATE INDEX i ON s (n)", "CREATE TOP LIST l ON s BY SUM(s.n)",
        "ALTER TABLE s AUTO_INCREMENT = 50", "RENAME TABLE s TO z", "CREATE PROCEDURE p() SELECT 1", "DROP PROCEDURE p", "SELECT * FROM s WHERE id = 1 FOR UPDATE", "CREATE DATABASE x", "DROP DATABASE brief", "DROP DATABASE shop", "ASK CONFIRM 1",
    ] {
        let e = b.run(q).expect_err(q);
        assert!(e.starts_with("1290") || q.contains("TOP LIST") && e.starts_with("1064"), "{q}: {e}");
    }
    for q in ["BEGIN", "SELECT 1", "COMMIT", "CREATE DATABASE IF NOT EXISTS shop", "SET autocommit = 1"] {
        b.ok(q);
    }
    assert_eq!(b.ok("SELECT id, n FROM s"), ["1 5"]);
    b.ok("USE beenga");

    // Dropped there while it is followed, and made again under its name.
    for q in ["USE brief", "INSERT INTO b (n) VALUES (1)", "USE beenga"] {
        a.ok(q);
    }
    there(&mut b, "brief", "SELECT COUNT(*) FROM b", "1");
    a.ok("DROP DATABASE brief");
    a.ok("CREATE DATABASE brief");
    for q in ["USE brief", "CREATE TABLE b (n INT NOT NULL)", "INSERT INTO b (n) VALUES (7), (8), (9)", "USE beenga"] {
        a.ok(q);
    }
    there(&mut b, "brief", "SELECT COUNT(*) FROM b", "3");
    a.ok("DROP DATABASE brief");
    until("dropped here too", || !b.ok("SHOW DATABASES").contains(&"brief".into()));
    let aside: Vec<_> = std::fs::read_dir(g.dbs().with_extension("aside")).unwrap().flatten().collect();
    assert_eq!(aside.len(), 2, "both are kept: {aside:?}");

    // What each says of the other.
    let says = b.ok("SHOW STANDBY");
    assert!(says.len() == 2 && says.iter().all(|r| r.starts_with("follows ")), "{says:?}");
    a.ok("INSERT INTO t (n) VALUES (3)");
    until("the first knows", || a.ok("SHOW STANDBY").iter().any(|r| r.starts_with("sent to root beenga 3 0 ")));

    // It takes over, while the other goes on.
    there(&mut b, "beenga", "SELECT COUNT(*) FROM t", "3");
    b.ok("TAKE OVER");
    assert!(!b_server.is_standby() && b.ok("SHOW STANDBY").is_empty());
    assert!(b.run("TAKE OVER").is_err());
    a.ok("INSERT INTO t (n) VALUES (1000)");
    b.ok("INSERT INTO t (n) VALUES (4)");
    for q in ["USE shop", "INSERT INTO s (n) VALUES (6)", "CREATE DATABASE own", "USE own", "CREATE TABLE o (n INT)", "USE beenga"] {
        b.ok(q);
    }
    std::thread::sleep(Duration::from_millis(1300));
    assert_eq!(b.ok("SELECT SUM(n), COUNT(*) FROM t"), ["10 4"], "it still follows");

    // Started again on its files, told to follow as before: it doesn't.
    let again = Home::new("c");
    std::fs::copy(g.0.join("main"), again.0.join("main")).unwrap();
    std::fs::copy(g.0.join("took-over"), again.0.join("took-over")).unwrap();
    let (c_server, pc) = serve(&again.0, Some(pa));
    assert!(!c_server.is_standby());
    Client::new(pc).ok("INSERT INTO t (n) VALUES (5)");

    // One that went its own way is told so, and is left as it is.
    let other = Home::new("d");
    std::fs::copy(g.0.join("main"), other.0.join("main")).unwrap();
    let (_d, pd) = serve(&other.0, Some(pa));
    let mut d = Client::new(pd);
    until("told", || d.ok("SHOW STANDBY").iter().any(|r| r.contains("never had these")));
    assert_eq!(d.ok("SELECT SUM(n), COUNT(*) FROM t"), ["10 4"]);
    for h in [g, again, other] {
        let _ = std::fs::remove_dir_all(h.0.with_extension("aside"));
        let _ = std::fs::remove_dir_all(h.dbs().with_extension("aside"));
    }
}

/// Dropped and made again between two of a standby's questions: the place it
/// had was in the old one, and nothing of the new one is sent as if after it.
#[test]
fn a_place_in_a_dropped_database_is_no_place_in_the_new_one() {
    let h = Home::new("again");
    let (_a, pa) = serve(&h.0, None);
    let (mut a, mut b) = (Client::new(pa), Client::new(pa));
    let fill = |a: &mut Client, from: usize, n: usize| {
        a.ok("CREATE DATABASE x");
        a.ok("USE x");
        a.ok("CREATE TABLE t (n INT NOT NULL)");
        (from..from + n).for_each(|i| drop(a.ok(&format!("INSERT INTO t (n) VALUES ({i})"))));
        a.ok("USE beenga");
    };
    fill(&mut a, 10, 3);
    let place = |rows: &[String]| {
        let mut w = rows[0].split(' ');
        (w.next().unwrap().parse::<usize>().unwrap(), w.next().unwrap().to_string())
    };
    // Where every database's log begins.
    let empty = Db::open(&h.0.join("empty"), Flush::System).unwrap().0.head().unwrap().1;
    let start = format!("SEND CHANGES OF x AFTER 0 '{}'", empty.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let all = b.ok(&start);
    let (n, head) = place(&all);
    assert_eq!((n, all.len()), (4, 5));
    let next = format!("SEND CHANGES OF x AFTER {n} '{head}'");
    assert_eq!(b.ok(&next).len(), 1, "nothing new");
    a.ok("DROP DATABASE x");
    assert!(b.run(&next).is_err_and(|e| e.starts_with("1049")));
    // Both times it held a place there when the database went.
    for (from, many) in [(20, 3), (30, 30)] {
        fill(&mut a, from, many);
        let r = b.run(&next);
        assert!(r.as_ref().is_err_and(|e| e.starts_with("1236")), "{r:?}");
        assert_eq!(b.ok(&start).len(), many + 2);
        a.ok("DROP DATABASE x");
        fill(&mut a, from + 50, many + 1);
        let r = b.run(&next);
        assert!(r.as_ref().is_err_and(|e| e.starts_with("1236")), "{r:?}");
        a.ok("DROP DATABASE x");
    }
    fill(&mut a, 90, 3);
    let now = b.ok(&start);
    let next = format!("SEND CHANGES OF x AFTER 4 '{}'", place(&now).1);
    assert_eq!(b.ok(&next).len(), 1);
    a.ok("DROP DATABASE x");
    fill(&mut a, 95, 9);
    let r = b.run(&next);
    assert!(r.as_ref().is_err_and(|e| e.starts_with("1236")), "made again since its last question: {r:?}");
}

/// Between a standby and the one it follows: sees each question, and can keep
/// an answer back.
struct Between {
    port: u16,
    /// Keep the answer to a question with this in it, while it is set.
    keep: Arc<Mutex<Option<&'static str>>>,
    kept: Arc<Mutex<Option<&'static str>>>,
}

impl Between {
    fn new(to: u16, seen: impl Fn(&str) + Send + Sync + 'static) -> Between {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let b = Between { port: l.local_addr().unwrap().port(), keep: Default::default(), kept: Default::default() };
        let (keep, kept, seen) = (b.keep.clone(), b.kept.clone(), Arc::new(seen));
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let s = TcpStream::connect(("127.0.0.1", to)).unwrap();
                let holding = Arc::new(Mutex::new(()));
                let (mut from, mut into, mut back, mut out) = (c.try_clone().unwrap(), s.try_clone().unwrap(), s, c);
                let (h, keep, kept, seen) = (holding.clone(), keep.clone(), kept.clone(), seen.clone());
                std::thread::spawn(move || {
                    let mut buf = vec![0; 1 << 16];
                    while let Ok(n @ 1..) = from.read(&mut buf) {
                        let q = String::from_utf8_lossy(&buf[..n]).to_string();
                        seen(&q);
                        let this = keep.lock().unwrap().filter(|k| q.contains(k));
                        let held = this.map(|_| h.lock().unwrap());
                        if into.write_all(&buf[..n]).is_err() {
                            return;
                        }
                        if this.is_some() {
                            // The other has answered by then: its answer waits below.
                            // Asked for places, it may take a second.
                            std::thread::sleep(Duration::from_millis(if q.contains("PLACES") { 1300 } else { 300 }));
                            *kept.lock().unwrap() = this;
                            while *keep.lock().unwrap() == this {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                        drop(held);
                    }
                });
                std::thread::spawn(move || {
                    let mut buf = vec![0; 1 << 16];
                    while let Ok(n @ 1..) = back.read(&mut buf) {
                        drop(holding.lock().unwrap());
                        if out.write_all(&buf[..n]).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        b
    }
    /// Keep back the next answer to such a question, letting go of any other; wait until there is one.
    fn keep(&self, what: &'static str) {
        *self.keep.lock().unwrap() = Some(what);
        until(what, || *self.kept.lock().unwrap() == Some(what));
    }
    fn let_go(&self) {
        *self.keep.lock().unwrap() = None;
    }
}

/// What the old one says is nothing to a server that took over, even if it was
/// asked before: neither its changes, nor that it has another database now.
/// And whatever a standby says it has is in its file already.
#[test]
fn an_answer_that_comes_after_it_took_over_changes_nothing() {
    for what in ["CHANGES OF `beenga`", "CHANGES OF `shop`"] {
        let (h, g) = (Home::new("old"), Home::new("new"));
        let (_a, pa) = serve(&h.0, None);
        let mut a = Client::new(pa);
        for q in ["CREATE TABLE t (n INT NOT NULL)", "INSERT INTO t (n) VALUES (1)", "CREATE DATABASE shop", "USE shop", "CREATE TABLE s (n INT NOT NULL)", "INSERT INTO s (n) VALUES (5)", "USE beenga"] {
            a.ok(q);
        }
        let unsafe_yet: Arc<Mutex<Vec<String>>> = Default::default();
        let (wrong, main, copy) = (unsafe_yet.clone(), g.0.join("main"), g.0.join("copy"));
        let seen = move |q: &str| {
            let Some(n) = q.split("CHANGES OF `beenga` AFTER ").nth(1).and_then(|r| r.split(' ').next()?.parse::<u64>().ok()) else { return };
            std::fs::copy(&main, &copy).unwrap();
            let has = Db::open(&copy, Flush::System).unwrap().0.head().unwrap().0;
            if has < n {
                wrong.lock().unwrap().push(format!("it says {n}, its file has {has}"));
            }
        };
        let between = Between::new(pa, seen);
        let (_b, pb) = serve(&g.0, Some(between.port));
        let mut b = Client::new(pb);
        until("both there", || b.run("SELECT COUNT(*) FROM t").is_ok_and(|r| r == ["1"]) && b.ok("USE beenga").is_empty() && b.ok("SHOW STANDBY").iter().filter(|r| r.split(' ').nth(2) != Some("0")).count() == 2);
        for i in 0..5 {
            a.ok(&format!("INSERT INTO t (n) VALUES ({i})"));
            until("one more", || b.ok("SELECT COUNT(*) FROM t") == [(i + 2).to_string()]);
        }
        between.keep("SEND PLACES");
        for q in ["INSERT INTO t (n) VALUES (100)", "DROP DATABASE shop", "CREATE DATABASE shop", "USE shop", "CREATE TABLE other (n INT NOT NULL)", "USE beenga"] {
            a.ok(q);
        }
        between.keep(what);
        b.ok("TAKE OVER");
        let rows = b.ok("SELECT COUNT(*) FROM t");
        between.let_go();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(b.ok("SELECT COUNT(*) FROM t"), rows, "{what}: changes came in after it took over");
        if what.contains("shop") {
            b.ok("USE shop");
            assert_eq!(b.ok("SELECT n FROM s"), ["5"], "its own database was put aside");
            b.ok("INSERT INTO s (n) VALUES (6)");
        }
        assert!(unsafe_yet.lock().unwrap().is_empty(), "{:?}", unsafe_yet.lock().unwrap());
        let _ = std::fs::remove_dir_all(g.dbs().with_extension("aside"));
    }
}

/// An account without every right is sent nothing and can't have it take over.
#[test]
fn only_an_account_with_every_right_is_sent_changes() {
    // The statements' form.
    let h = Home::new("form");
    let (_a, pa) = serve(&h.0, None);
    let mut a = Client::new(pa);
    for q in ["SEND", "SEND PLACES", "SEND CHANGES", "SEND CHANGES OF beenga", "SEND CHANGES OF beenga AFTER 0 'xyz'", "SEND CHANGES OF beenga AFTER -1 ''"] {
        assert!(a.run(q).is_err_and(|e| e.starts_with("1064")), "{q}");
    }
    assert!(a.run(&format!("SEND CHANGES OF nope AFTER 0 '{}'", "0".repeat(64))).is_err_and(|e| e.starts_with("1049")));
    assert!(a.run(&format!("SEND CHANGES OF beenga AFTER 0 '{}'", "0".repeat(64))).is_err_and(|e| e.starts_with("1236")));
    assert!(a.run("TAKE OVER").is_err_and(|e| e.contains("isn't a standby")));
}

/// The one followed has deleted its old history: a standby that is new, and
/// one that was off meanwhile, are sent all rows, and follow on from there.
/// Connections to the standby go on after connecting again.
#[test]
fn a_standby_catches_up_though_the_history_is_gone() {
    let (h, g) = (Home::new("gone-a"), Home::new("gone-b"));
    let (_a, pa) = serve(&h.0, None);
    let mut a = Client::new(pa);
    a.ok("CREATE DATABASE shop");
    let more = |a: &mut Client, from: usize| {
        for db in ["beenga", "shop"] {
            a.ok(&format!("USE {db}"));
            a.ok("CREATE TABLE IF NOT EXISTS t (n INT NOT NULL, c VARCHAR(300) NOT NULL)");
            for i in from..from + 4 {
                for k in 0..5 {
                    a.ok(&format!("INSERT INTO t (n, c) VALUES ({}, '{}')", i * 10 + k, "w".repeat(250)));
                }
                a.ok("CHECKPOINT");
            }
            a.ok("USE beenga");
        }
    };
    let forget = |h: &Home| {
        for p in [h.0.join("main"), h.dbs().join("shop/data")] {
            assert!(fold(&p, &Look(None)).unwrap().unwrap().parts > 0);
        }
    };
    let same = |a: &mut Client, port: u16, what: &str| {
        for db in ["beenga", "shop"] {
            let q = "SELECT COUNT(*), SUM(n), MAX(id) FROM t";
            a.ok(&format!("USE {db}"));
            let want = a.ok(q);
            a.ok("USE beenga");
            until(&format!("{what}: {db}: {want:?}"), || {
                std::panic::catch_unwind(|| {
                    let mut b = Client::new(port);
                    b.run(&format!("USE {db}")).and_then(|_| b.run(q)).is_ok_and(|r| r == want)
                })
                .is_ok_and(|x| x)
            });
        }
    };
    more(&mut a, 0);
    forget(&h);
    more(&mut a, 10);

    // New.
    let (server, pb) = serve(&g.0, Some(pa));
    same(&mut a, pb, "new");
    assert!(Client::new(pb).run("INSERT INTO t (n, c) VALUES (1, 'x')").is_err_and(|e| e.starts_with("1290")), "it takes writes");
    more(&mut a, 20);
    same(&mut a, pb, "goes on");
    // Deleted while it follows, and is not behind: nothing is sent again.
    until("up to date", || a.ok("SHOW STANDBY").iter().all(|r| r.contains(" 0 ")));
    let asides = |g: &Home| (1..9).filter(|i| g.0.join(format!("dbs.main{i}")).exists()).count();
    assert_eq!(asides(&g), 1);
    forget(&h);
    more(&mut a, 30);
    same(&mut a, pb, "deleted meanwhile");
    assert_eq!(asides(&g), 1);

    // Off for a while: a copy of its files, as they are now, is one that was.
    let late = Home::new("gone-c");
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            if e.path().is_dir() {
                copy(&e.path(), &to.join(e.file_name()));
            } else {
                std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }
    copy(&g.0, &late.0);
    more(&mut a, 40);
    forget(&h);
    more(&mut a, 50);
    let n = asides(&late);
    let (_c, pc) = serve(&late.0, Some(pa));
    same(&mut a, pc, "off for a while");
    assert_eq!(asides(&late), n + 1, "the main one there before is kept");

    // One with rows of its own that never followed is left as it is.
    let mine = Home::new("gone-d");
    let mut db = open_file(&mine.0.join("main")).unwrap();
    db.execute("CREATE TABLE precious (n INT)").unwrap();
    drop(db);
    let (_d, pd) = serve(&mine.0, Some(pa));
    let mut d = Client::new(pd);
    until("told", || d.ok("SHOW STANDBY").iter().any(|r| r.contains("never followed another")));
    assert_eq!(d.ok("SELECT COUNT(*) FROM precious"), ["0"]);

    // It takes over, and nothing replaces it any more.
    same(&mut a, pb, "before it takes over");
    Client::new(pb).ok("TAKE OVER");
    assert!(!server.is_standby() && !g.0.join("took-over.follows").exists() && !g.0.join("took-follows").exists());
    Client::new(pb).ok("INSERT INTO t (n, c) VALUES (1, 'x')");
}

/// All rows are on their way when it takes over: what it had stays, and is
/// written to. And before the first question after they came, it is noted
/// that it follows: stopped there, it must be sent them again if need be.
#[test]
fn a_whole_database_that_comes_after_it_took_over_changes_nothing() {
    let (h, g) = (Home::new("whole-a"), Home::new("whole-b"));
    let (_a, pa) = serve(&h.0, None);
    let mut a = Client::new(pa);
    a.ok("CREATE TABLE t (n INT NOT NULL, c VARCHAR(300) NOT NULL)");
    let more = |a: &mut Client| {
        for _ in 0..4 {
            (0..5).for_each(|_| drop(a.ok(&format!("INSERT INTO t (n, c) VALUES (1, '{}')", "w".repeat(250)))));
            a.ok("CHECKPOINT");
        }
    };
    more(&mut a);
    fold(&h.0.join("main"), &Look(None)).unwrap().unwrap();
    // Taken whole, and noted by the first question after.
    let (marker, wrong) = (g.0.join("took-over").with_extension("follows"), Arc::new(Mutex::new(Vec::new())));
    let (m, w) = (marker.clone(), wrong.clone());
    let seen = move |q: &str| {
        if q.contains("CHANGES OF `beenga` AFTER ") && !q.contains("AFTER 0 ") && !m.exists() {
            w.lock().unwrap().push(q.to_string());
        }
    };
    let between = Between::new(pa, seen);
    let (_b, pb) = serve(&g.0, Some(between.port));
    let count = |port: u16| std::panic::catch_unwind(|| Client::new(port).run("SELECT COUNT(*) FROM t")).unwrap_or(Err("none".into()));
    until("sent whole", || count(pb).is_ok_and(|r| r == ["20"]));
    assert!(wrong.lock().unwrap().is_empty() && marker.exists(), "{:?}", wrong.lock().unwrap());

    // A copy of it that was off since, and asks for all again.
    let late = Home::new("whole-c");
    for f in ["main", "main.base", "main.pages", "took-over.follows"] {
        let _ = std::fs::copy(g.0.join(f), late.0.join(f));
    }
    let _ = std::fs::copy(&marker, late.0.join(marker.file_name().unwrap()));
    more(&mut a);
    fold(&h.0.join("main"), &Look(None)).unwrap().unwrap();
    *between.keep.lock().unwrap() = Some("BASE OF");
    let (_c, pc) = serve(&late.0, Some(between.port));
    until("asked for all", || *between.kept.lock().unwrap() == Some("BASE OF"));
    let mut c = Client::new(pc);
    c.ok("TAKE OVER");
    c.ok("INSERT INTO t (n, c) VALUES (7, 'mine')");
    between.let_go();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(c.ok("SELECT COUNT(*), MAX(n) FROM t"), ["21 7"]);
    assert_eq!(count(pc).unwrap(), ["21"]);
    assert!(!late.0.join("dbs.main1").exists(), "it was replaced");
}

/// It takes over once the last of the rows has come and before they are put
/// in place: still nothing is replaced. The answer kept back is the empty one
/// that says there is no more, which a server sent whole before told us of.
#[test]
fn one_that_takes_over_at_the_last_moment_keeps_what_it_has() {
    let (h, g) = (Home::new("last-a"), Home::new("last-b"));
    let (_a, pa) = serve(&h.0, None);
    let mut a = Client::new(pa);
    a.ok("CREATE TABLE t (n INT NOT NULL, c VARCHAR(300) NOT NULL)");
    let more = |a: &mut Client| {
        for _ in 0..4 {
            (0..5).for_each(|_| drop(a.ok(&format!("INSERT INTO t (n, c) VALUES (1, '{}')", "w".repeat(250)))));
            a.ok("CHECKPOINT");
        }
        fold(&h.0.join("main"), &Look(None)).unwrap().unwrap();
    };
    more(&mut a);
    let last = Arc::new(Mutex::new(String::new()));
    let l = last.clone();
    let between = Between::new(pa, move |q: &str| {
        if let Some(i) = q.find("BASE OF `beenga` PIECE ") {
            *l.lock().unwrap() = q[i..].to_string();
        }
    });
    let count = |port: u16| std::panic::catch_unwind(|| Client::new(port).run("SELECT COUNT(*) FROM t")).unwrap_or(Err("none".into()));
    let copy = |to: &Home| {
        for f in ["main", "main.base", "main.pages", "took-over.follows"] {
            let _ = std::fs::copy(g.0.join(f), to.0.join(f));
        }
    };
    let (_b, pb) = serve(&g.0, Some(between.port));
    until("sent whole", || count(pb).is_ok_and(|r| r == ["20"]));
    until("noted that it follows", || g.0.join("took-over.follows").exists());
    // Two that were off since. One is sent all, and those connected to it hear of it.
    let (one, two) = (Home::new("last-c"), Home::new("last-d"));
    copy(&one);
    copy(&two);
    more(&mut a);
    *between.keep.lock().unwrap() = Some("BASE OF");
    let (_c, pc) = serve(&one.0, Some(between.port));
    until("asked for all", || *between.kept.lock().unwrap() == Some("BASE OF"));
    let mut early = Client::new(pc);
    assert_eq!(early.ok("SELECT COUNT(*) FROM t"), ["20"]);
    between.let_go();
    until("sent whole again", || count(pc).is_ok_and(|r| r == ["40"]));
    let r = early.run("SELECT COUNT(*) FROM t");
    assert!(r.as_ref().is_err_and(|e| e.starts_with("1053")), "one that read in the old rows isn't told: {r:?}");
    // The other takes over with all of it there.
    let q: &'static str = Box::leak(last.lock().unwrap().clone().into_boxed_str());
    *between.keep.lock().unwrap() = Some(q);
    let (_d, pd) = serve(&two.0, Some(between.port));
    until("asked for the last", || *between.kept.lock().unwrap() == Some(q));
    let mut d = Client::new(pd);
    d.ok("TAKE OVER");
    d.ok("INSERT INTO t (n, c) VALUES (7, 'mine')");
    between.let_go();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(count(pd).unwrap(), ["21"]);
    assert_eq!(d.ok("SELECT COUNT(*), MAX(n) FROM t"), ["21 7"]);
    assert!(!two.0.join("dbs.main1").exists(), "it was replaced");
}
