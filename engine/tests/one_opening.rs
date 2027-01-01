//! A database is opened once, whoever asks for it and whenever: two engines
//! on one file each write over what the other wrote.
#![cfg(all(unix, feature = "server"))]

use beenga_engine::db::Db;
use beenga_engine::server::{Server, Store};
use beenga_engine::Flush;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;

struct Folders(PathBuf);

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
        std::fs::OpenOptions::new().create(true).append(true).open(&data).map_err(|e| e.to_string())?;
        // Long enough that all who ask at once are in here at once.
        std::thread::sleep(std::time::Duration::from_millis(3));
        Db::open(&data, Flush::Never).map(|(db, _)| Some(db)).map_err(|e| e.to_string())
    }
    fn remove(&self, name: &str) -> Result<(), String> {
        std::fs::remove_dir_all(self.0.join(name)).map_err(|e| e.to_string())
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
    fn new(port: u16) -> Client {
        let mut c = Client(TcpStream::connect(("127.0.0.1", port)).unwrap());
        c.packet().unwrap();
        let mut b = (0x200u32 | 0x8000 | 0x80000).to_le_bytes().to_vec();
        b.extend([0; 28]);
        b.extend(b"root\0\0");
        c.say(1, &b);
        assert_eq!(c.packet().unwrap()[0], 0);
        c
    }
    fn say(&mut self, seq: u8, b: &[u8]) {
        let mut out = (b.len() as u32).to_le_bytes()[..3].to_vec();
        out.push(seq);
        out.extend(b);
        self.0.write_all(&out).unwrap();
    }
    /// None if it was done, or why not. For statements that give no rows.
    fn run(&mut self, sql: &str) -> Option<String> {
        self.say(0, &[&[3], sql.as_bytes()].concat());
        let b = self.packet().unwrap();
        (b[0] == 0xff).then(|| String::from_utf8_lossy(&b[9..]).to_string())
    }
}

/// Clients that make, use, write to and drop the same database at once, as a
/// pool of connections does when an app first starts: what was said to be
/// done is in the file, and the file is whole.
#[test]
fn a_database_made_and_used_at_once_is_opened_once() {
    let dir = std::env::temp_dir().join(format!("beenga-once-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut server = Server::new(Db::in_memory(), None, None);
    server.store = Some(Box::new(Folders(dir.clone())));
    let server = Arc::new(server);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let server = server.clone();
            std::thread::spawn(move || drop(server.serve(s)));
        }
    });
    for round in 0..12 {
        let name = format!("d{}", round % 3);
        let start = std::sync::Barrier::new(8);
        let done: Vec<u64> = std::thread::scope(|s| {
            let all: Vec<_> = (0..8)
                .map(|i| {
                    let (name, start) = (&name, &start);
                    s.spawn(move || {
                        let mut c = Client::new(port);
                        start.wait();
                        let made = if i % 2 == 0 { c.run(&format!("CREATE DATABASE IF NOT EXISTS {name}")) } else { None };
                        assert_eq!(made, None);
                        while let Some(e) = c.run(&format!("USE {name}")) {
                            assert!(e.contains("Unknown database"), "{e}");
                        }
                        if let Some(e) = c.run("CREATE TABLE t (n INT NOT NULL)") {
                            assert!(e.contains("already"), "{e}");
                        }
                        let n = (0..10).filter(|_| c.run("INSERT INTO t (n) VALUES (1)").is_none()).count() as u64;
                        assert_eq!(c.run("USE beenga"), None);
                        n
                    })
                })
                .collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(done, [10; 8], "round {round}");
        // From a copy of the file: what a restart would find.
        let copy = dir.with_extension("copy");
        std::fs::copy(dir.join(&name).join("data"), &copy).unwrap();
        let (mut db, _) = Db::open(&copy, Flush::Never).unwrap_or_else(|e| panic!("round {round}: {e}"));
        assert_eq!(db.execute("SELECT COUNT(*) FROM t").unwrap().rows()[0][0].to_string(), (80 * [1, 2, 3, 1][round / 3]).to_string(), "round {round}");
        drop(db);
        std::fs::remove_file(&copy).unwrap();
        if round >= 6 {
            // Dropped while others ask for it: gone, or as it was, and never half.
            std::thread::scope(|s| {
                s.spawn(|| Client::new(port).run(&format!("DROP DATABASE {name}")));
                for _ in 0..4 {
                    s.spawn(|| {
                        let mut c = Client::new(port);
                        for _ in 0..10 {
                            if let Some(e) = c.run(&format!("USE {name}")) {
                                assert!(e.contains("Unknown database"), "{e}");
                            }
                            c.run("USE beenga");
                        }
                    });
                }
            });
            while Client::new(port).run(&format!("DROP DATABASE IF EXISTS {name}")).is_some() {}
            assert!(!dir.join(&name).exists());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The engine itself: a file that is open isn't opened again, before and after
/// its log is cut, and is once it was closed.
#[test]
fn a_file_that_is_open_is_not_opened_again() {
    let dir = std::env::temp_dir().join(format!("beenga-twice-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let data = dir.join("data");
    let open = || {
        let mut p = beenga_engine::db::Paging::new(dir.join("data.pages"));
        p.part = 1;
        Db::open_paged(p, |_| Ok(Box::new(beenga_engine::log::Disk::open(&data, Flush::System)?))).map(|x| x.0)
    };
    let refused = || {
        let e = open().err().expect("opened twice").to_string();
        assert!(e.contains("open already"), "{e}");
    };
    let mut db = open().unwrap();
    // Held on to past the end of the database, as a connection may.
    let group = db.group_commit().unwrap();
    refused();
    db.execute("CREATE TABLE t (n INT NOT NULL)").unwrap();
    for i in 0..200 {
        db.execute(&format!("INSERT INTO t (n) VALUES ({i})")).unwrap();
    }
    group.wait(group.written()).unwrap();
    db.checkpoint().unwrap();
    assert!(dir.join("data.parts").is_dir(), "it wasn't cut");
    refused();
    db.execute("INSERT INTO t (n) VALUES (1)").unwrap();
    drop(db);
    let mut db = open().unwrap();
    assert_eq!(db.execute("SELECT COUNT(*) FROM t").unwrap().rows()[0][0].to_string(), "201");
    drop((db, group));
    let _ = std::fs::remove_dir_all(&dir);
}
