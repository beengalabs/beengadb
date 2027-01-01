//! One database put back from a backup while the server runs.
#![cfg(all(unix, feature = "server"))]

use beenga_engine::backup;
use beenga_engine::db::{Db, Paging};
use beenga_engine::base::Look;
use beenga_engine::log::Disk;
use beenga_engine::server::backups::Backups;
use beenga_engine::server::{Server, Store};
use beenga_engine::Flush;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

fn open(folder: &Path) -> Db {
    std::fs::create_dir_all(folder).unwrap();
    let data = folder.join("data");
    Db::open_paged(Paging { every: 40, ..Paging::new(folder.join("data.pages")) }, |_| Ok(Box::new(Disk::open(&data, Flush::System)?))).unwrap().0
}

/// `<at>/data.databases/<name>`, as `beengad` keeps them.
struct Folders {
    at: PathBuf,
    /// How long it takes to bring one out.
    slow: Arc<AtomicU64>,
}

impl Store for Folders {
    fn names(&self) -> Vec<String> {
        let Ok(l) = std::fs::read_dir(self.at.join("data.databases")) else { return vec![] };
        l.flatten().filter(|e| e.path().join("data").is_file()).map(|e| e.file_name().into_string().unwrap()).collect()
    }
    fn open(&self, name: &str, create: bool) -> Result<Option<Db>, String> {
        let f = self.at.join("data.databases").join(name);
        Ok((create || f.join("data").is_file()).then(|| open(&f)))
    }
    fn remove(&self, name: &str) -> Result<(), String> {
        std::fs::remove_dir_all(self.at.join("data.databases").join(name)).map_err(|e| e.to_string())
    }
    fn bring(&self, from: &Path, name: Option<&str>) -> Result<PathBuf, String> {
        std::thread::sleep(Duration::from_millis(self.slow.load(SeqCst)));
        let to = self.at.join("coming");
        let _ = std::fs::remove_dir_all(&to);
        backup::bring(from, name, &to, &Look(None)).map(|_| to).map_err(|e| e.to_string())
    }
    fn settle(&self, place: &Path, name: &str) -> Result<(), String> {
        let to = self.at.join("data.databases").join(name);
        if to.exists() {
            // Let go of, but for a commit whose sync isn't over: that ends by itself.
            let t = Instant::now();
            while let Err(e) = Disk::open(&to.join("data"), Flush::System) {
                if t.elapsed() > Duration::from_secs(5) {
                    return Err(format!("it is held on to: {e}"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let aside = self.at.join("aside");
            let _ = std::fs::remove_dir_all(&aside);
            std::fs::rename(&to, &aside).unwrap();
        }
        backup::mark_put_back(place, SystemTime::now()).unwrap();
        std::fs::rename(place, &to).map_err(|e| e.to_string())
    }
}

struct Client(TcpStream);

impl Client {
    fn packet(&mut self) -> std::io::Result<Vec<u8>> {
        let mut h = [0; 4];
        self.0.read_exact(&mut h)?;
        let mut b = vec![0; u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize];
        self.0.read_exact(&mut b)?;
        Ok(b)
    }
    fn say(&mut self, seq: u8, b: &[u8]) {
        let mut out = (b.len() as u32).to_le_bytes()[..3].to_vec();
        out.push(seq);
        out.extend(b);
        self.0.write_all(&out).unwrap();
    }
    fn new(port: u16, db: &str) -> Client {
        let mut c = Client(TcpStream::connect(("127.0.0.1", port)).unwrap());
        c.0.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        c.packet().unwrap();
        let mut b = (0x200u32 | 0x8000 | 0x80000).to_le_bytes().to_vec();
        b.extend([0; 28]);
        b.extend(b"root\0\0");
        c.say(1, &b);
        assert_eq!(c.packet().unwrap()[0], 0);
        assert_eq!(c.run(&format!("USE {db}")), "ok");
        c
    }
    /// `ok`, the error, or the first value of the first row.
    fn run(&mut self, sql: &str) -> String {
        self.say(0, &[&[3], sql.as_bytes()].concat());
        let b = match self.packet() {
            Err(e) => return format!("closed: {e}"),
            Ok(b) => b,
        };
        match b[0] {
            0 => return "ok".into(),
            0xff => return format!("E{} {}", u16::from_le_bytes([b[1], b[2]]), String::from_utf8_lossy(&b[9..])),
            _ => {}
        }
        let (mut ends, mut first) = (0, None);
        while ends < 2 {
            let p = self.packet().unwrap();
            if p[0] == 0xfe && p.len() < 9 {
                ends += 1;
            } else if ends == 1 && first.is_none() {
                first = Some(String::from_utf8_lossy(&p[1..1 + p[0] as usize]).to_string());
            }
        }
        first.unwrap_or_default()
    }
}

struct Served {
    dir: PathBuf,
    port: u16,
    server: Arc<Server>,
    slow: Arc<AtomicU64>,
}

fn serve(name: &str) -> Served {
    let dir = std::env::temp_dir().join(format!("beenga-back-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let slow = Arc::new(AtomicU64::new(0));
    let mut server = Server::new(open(&dir), None, None);
    server.store = Some(Box::new(Folders { at: dir.clone(), slow: slow.clone() }));
    server.group_commit();
    let (hour, folder) = (Duration::from_secs(3600), dir.join("kept"));
    server.backups = Some(Backups { data: dir.join("data"), folder, every: hour, days: 7, then: None, program: "none".into(), again: hour, now: Default::default() });
    let server = Arc::new(server);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let s = server.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let s = s.clone();
            std::thread::spawn(move || drop(s.serve(c)));
        }
    });
    Served { dir, port, server, slow }
}

impl Served {
    /// A backup now: its name.
    fn keep(&self) -> Result<String, String> {
        // Its name is a second.
        std::thread::sleep(Duration::from_millis(1100));
        let r = backup::dated(&self.dir.join("data"), &self.dir.join("kept"), 7, SystemTime::now(), &Look(None)).map_err(|e| e.to_string())?;
        Ok(r.0.file_name().unwrap().to_str().unwrap().to_string())
    }
    fn at(&self, db: &str) -> Client {
        Client::new(self.port, db)
    }
}

const TOTAL: &str = "SELECT CONCAT(COUNT(*), ' ', SUM(n)) FROM t";

/// In the place of one that is in use, beside it, and where there is none any
/// more. Those in it are sent away and change nothing after; backups go on.
#[test]
fn a_database_is_put_back_while_it_is_used() {
    let s = serve("used");
    let mut boss = s.at("beenga");
    assert_eq!([boss.run("CREATE DATABASE shop"), boss.run("CREATE DATABASE other")], ["ok", "ok"]);
    let mut a = s.at("shop");
    assert_eq!(a.run("CREATE TABLE t (n INT NOT NULL)"), "ok");
    for i in 0..100 {
        assert_eq!(a.run(&format!("INSERT INTO t (n) VALUES ({i})")), "ok");
    }
    let good = s.keep().unwrap();
    assert_eq!(a.run("DELETE FROM t WHERE n >= 10"), "ok");
    for _ in 0..60 {
        assert_eq!(a.run("UPDATE t SET n = n + 1 WHERE id = 1"), "ok");
    }
    s.keep().unwrap();
    // Beside it: all as it was there, and who is in it goes on.
    assert_eq!(boss.run(&format!("RESTORE DATABASE shop FROM '{good}' AS before")), "ok");
    assert_eq!((s.at("before").run(TOTAL), a.run(TOTAL)), ("100 4950".into(), "10 105".into()));
    assert!(boss.run(&format!("RESTORE DATABASE shop FROM '{good}' AS before")).starts_with("E1007"));

    // In its place, with writers going at it and one in the middle of a transaction.
    let mut mid = s.at("shop");
    assert_eq!([mid.run("BEGIN"), mid.run("UPDATE t SET n = 5000 WHERE id = 2")], ["ok", "ok"]);
    let (stop, after) = (AtomicBool::new(false), AtomicBool::new(false));
    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..4)
            .map(|i| {
                let (s, stop, after) = (&s, &stop, &after);
                scope.spawn(move || {
                    let mut c = s.at("shop");
                    let mut n = 0;
                    while !stop.load(SeqCst) {
                        let late = after.load(SeqCst);
                        match c.run(&format!("UPDATE t SET n = n + 1 WHERE id = {}", 3 + i)).as_str() {
                            "ok" => assert!(!late, "a connection from before still writes"),
                            e => {
                                assert!(e.starts_with("E1053") || e.contains("connect again"), "{e}");
                                return n;
                            }
                        }
                        n += 1;
                    }
                    panic!("it was never sent away");
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(boss.run(&format!("RESTORE DATABASE shop FROM '{good}'")), "ok");
        after.store(true, SeqCst);
        assert!(writers.into_iter().map(|w| w.join().unwrap()).sum::<u64>() > 0);
        stop.store(true, SeqCst);
    });
    assert!(mid.run("COMMIT").starts_with("E1053"));
    assert!(mid.run("SELECT 1").starts_with("closed"), "the connection ends");
    assert_eq!(s.at("shop").run(TOTAL), "100 4950");
    // It has fewer transactions than the last backup knows, and no damage.
    let next = s.keep().unwrap();
    assert_eq!(backup::says(&s.dir.join("kept").join(next)).unwrap().len(), 4);
    assert_eq!(s.at("shop").run("INSERT INTO t (n) VALUES (1)"), "ok");

    // From inside it: the one who asks goes on in the new one.
    let mut b = s.at("shop");
    assert_eq!(b.run(&format!("RESTORE DATABASE shop FROM '{good}'")), "ok");
    assert_eq!(b.run(TOTAL), "100 4950");
    drop(b);
    // Dropped by mistake.
    while boss.run("DROP DATABASE shop") != "ok" {}
    assert_eq!(boss.run(&format!("RESTORE DATABASE shop FROM '{good}'")), "ok");
    assert_eq!(s.at("shop").run(TOTAL), "100 4950");
    let _ = std::fs::remove_dir_all(&s.dir);
}

/// Bringing one out takes long: nobody waits for it, two at once are not
/// taken, and a name that was made meanwhile is left alone. What can't be
/// done changes nothing.
#[test]
fn what_cannot_be_put_back_changes_nothing() {
    let s = serve("not");
    let mut boss = s.at("beenga");
    assert_eq!(boss.run("CREATE DATABASE shop"), "ok");
    let mut a = s.at("shop");
    assert_eq!([a.run("CREATE TABLE t (n INT NOT NULL)"), a.run("INSERT INTO t (n) VALUES (7)")], ["ok", "ok"]);
    let good = s.keep().unwrap();
    assert_eq!(a.run("INSERT INTO t (n) VALUES (8)"), "ok");
    for (q, why) in [
        (format!("RESTORE DATABASE shop FROM '../kept/{good}'"), "no backup"),
        ("RESTORE DATABASE shop FROM '20200101T000000Z'".into(), "no backup"),
        (format!("RESTORE DATABASE nosuch FROM '{good}'"), "no database nosuch"),
        (format!("RESTORE DATABASE beenga FROM '{good}'"), "main database"),
        (format!("RESTORE DATABASE shop FROM '{good}' AS mysql"), "main database"),
        (format!("RESTORE DATABASE shop FROM '{good}' AS `../x`"), "E1102"),
        (format!("RESTORE DATABASE shop FROM '{good}' x"), "E1064"),
        (format!("RESTORE DATABASE shop FROM {good}"), "E1064"),
        ("RESTORE DATABASE shop".into(), "E1064"),
    ] {
        let said = boss.run(&q);
        assert!(said.contains(why), "{q}: {said}");
        assert_eq!(a.run(TOTAL), "2 15", "{q}");
    }
    // Damaged where it is kept.
    let kept = s.dir.join("kept").join(&good).join("databases/shop/data");
    let whole = std::fs::read(&kept).unwrap();
    let mut bad = whole.clone();
    bad[whole.len() / 3] ^= 1;
    std::fs::write(&kept, &bad).unwrap();
    let said = boss.run(&format!("RESTORE DATABASE shop FROM '{good}'"));
    assert!(said.starts_with("E1105"), "{said}");
    assert_eq!(a.run(TOTAL), "2 15");
    std::fs::write(&kept, &whole).unwrap();

    s.slow.store(800, SeqCst);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| s.at("beenga").run(&format!("RESTORE DATABASE shop FROM '{good}' AS made")));
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        let said = boss.run(&format!("RESTORE DATABASE shop FROM '{good}' AS second"));
        assert!(said.contains("another database is being put back"), "{said}");
        assert_eq!([a.run("INSERT INTO t (n) VALUES (9)"), boss.run("CREATE DATABASE made")], ["ok", "ok"]);
        assert!(t.elapsed() < Duration::from_millis(400), "they waited {:?}", t.elapsed());
        assert!(first.join().unwrap().starts_with("E1007"));
    });
    assert!(!s.dir.join("coming").exists());
    assert_eq!((s.at("made").run("SELECT COUNT(*) FROM t").contains("t"), a.run(TOTAL)), (true, "3 24".into()));
    assert_eq!(s.server.main_base().name, "beenga");
    let _ = std::fs::remove_dir_all(&s.dir);
}
