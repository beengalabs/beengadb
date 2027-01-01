//! One load client for three servers, over TCP: BeengaDB and MySQL by
//! MySQL's protocol, PostgreSQL by its own (simple queries). It does as
//! little as a client can, so what it measures is the server.
//!
//!   cargo run --release --example wire -- <mysql|pg> <port> <database or -> <clients> <seconds> <stmt|read|txn|add|none>
//!
//! The port may have a host before it: `10.0.0.2:3306`. With WIRE_PREP=1 the
//! adds and reads are prepared once for each connection and then run by their
//! handle, with the values sent apart, as most drivers can.
//!
//! `add` is one-row changes and nothing else. With WIRE_TLS=1, and built with
//! `--features server`, a MySQL connection is encrypted; whose certificate the
//! server shows isn't checked.
//!
//! `none` is SELECT 1: what a round trip costs with nothing to do.
//! The tables: 100,000 members, 100 to a team.
//! Prints one line of JSON. No login but root or postgres without a password.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

const READ: &str = "SELECT SUM(points) FROM member WHERE team_id = ";
const ADD: &str = "UPDATE member SET points = points + 1 WHERE id = ";

trait Bytes: Read + Write + Send {}
impl<T: Read + Write + Send> Bytes for T {}

#[cfg(not(feature = "server"))]
fn encrypted(_: TcpStream) -> Box<dyn Bytes> {
    panic!("WIRE_TLS needs --features server")
}

#[cfg(feature = "server")]
fn encrypted(s: TcpStream) -> Box<dyn Bytes> {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, Error, SignatureScheme};
    /// For a load test against one's own server on one's own machine.
    #[derive(Debug)]
    struct Anyone(Arc<rustls::crypto::CryptoProvider>);
    impl ServerCertVerifier for Anyone {
        fn verify_server_cert(&self, _: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
    let p = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let c = rustls::ClientConfig::builder_with_provider(p.clone()).with_safe_default_protocol_versions().unwrap().dangerous().with_custom_certificate_verifier(Arc::new(Anyone(p))).with_no_client_auth();
    let c = rustls::ClientConnection::new(Arc::new(c), "localhost".try_into().unwrap()).unwrap();
    Box::new(rustls::StreamOwned::new(c, s))
}

struct Conn {
    s: Box<dyn Bytes>,
    buf: Vec<u8>,
    at: usize,
    pg: bool,
}

impl Conn {
    fn open(pg: bool, at: &str, db: &str) -> Conn {
        let s = TcpStream::connect(at).unwrap();
        s.set_nodelay(true).unwrap();
        let mut c = Conn { s: Box::new(s.try_clone().unwrap()), buf: Vec::new(), at: 0, pg };
        if pg {
            let body = format!("user\0postgres\0database\0{db}\0\0");
            let mut m = ((8 + body.len()) as u32).to_be_bytes().to_vec();
            m.extend(196608u32.to_be_bytes());
            m.extend(body.as_bytes());
            c.s.write_all(&m).unwrap();
            c.pg_ready().unwrap();
        } else {
            c.packet();
            // Protocol 4.1, transactions, secure connection, plugin names; a database if named.
            let tls = std::env::var("WIRE_TLS").is_ok_and(|v| v == "1");
            let caps: u32 = 0x200 | 0x2000 | 0x8000 | 0x80000 | if db == "-" { 0 } else { 8 } | if tls { 0x800 } else { 0 };
            let mut m = caps.to_le_bytes().to_vec();
            m.extend((16u32 << 20).to_le_bytes());
            m.push(45);
            m.extend([0; 23]);
            if tls {
                c.send(1, &m);
                c.s = encrypted(s);
            }
            m.extend(b"root\0\0");
            if db != "-" {
                m.extend(db.as_bytes());
                m.push(0);
            }
            m.extend(b"caching_sha2_password\0");
            c.send(1 + tls as u8, &m);
            loop {
                let (seq, p) = c.packet();
                match p[0] {
                    0 => break,
                    0xfe => c.send(seq + 1, &[]),
                    1 => {} // more of the login: an OK follows
                    _ => panic!("login: {}", String::from_utf8_lossy(&p)),
                }
            }
        }
        c
    }
    fn send(&mut self, seq: u8, body: &[u8]) {
        let mut m = (body.len() as u32).to_le_bytes().to_vec();
        m[3] = seq;
        m.extend(body);
        self.s.write_all(&m).unwrap();
    }
    fn need(&mut self, n: usize) {
        while self.buf.len() - self.at < n {
            if self.at > 0 {
                self.buf.drain(..self.at);
                self.at = 0;
            }
            let mut b = [0u8; 16384];
            let got = self.s.read(&mut b).unwrap();
            assert!(got > 0, "the server hung up");
            self.buf.extend_from_slice(&b[..got]);
        }
    }
    fn packet(&mut self) -> (u8, Vec<u8>) {
        self.need(4);
        let h = &self.buf[self.at..self.at + 4];
        let (n, seq) = (u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize, h[3]);
        self.need(4 + n);
        let p = self.buf[self.at + 4..self.at + 4 + n].to_vec();
        self.at += 4 + n;
        (seq, p)
    }
    fn pg_ready(&mut self) -> Result<(), String> {
        let mut err = None;
        loop {
            self.need(5);
            let t = self.buf[self.at];
            let n = u32::from_be_bytes(self.buf[self.at + 1..self.at + 5].try_into().unwrap()) as usize;
            self.need(1 + n);
            let body = &self.buf[self.at + 5..self.at + 1 + n];
            match t {
                b'E' => err = Some(String::from_utf8_lossy(body).into_owned()),
                b'R' if body[..4] != [0; 4] => panic!("PostgreSQL asked for a password"),
                _ => {}
            }
            self.at += 1 + n;
            if t == b'Z' {
                return err.map_or(Ok(()), Err);
            }
        }
    }
    fn query(&mut self, sql: &str) -> Result<(), String> {
        if self.pg {
            let mut m = vec![b'Q'];
            m.extend(((sql.len() + 5) as u32).to_be_bytes());
            m.extend(sql.as_bytes());
            m.push(0);
            self.s.write_all(&m).unwrap();
            return self.pg_ready();
        }
        let mut m = ((sql.len() + 1) as u32).to_le_bytes().to_vec();
        m.push(3);
        m.extend(sql.as_bytes());
        self.s.write_all(&m).unwrap();
        self.answer()
    }
    /// The statement with one value after it, prepared: its handle.
    fn prepare(&mut self, n: u32, text: &str) -> u32 {
        if self.pg {
            // Parse, with one bigint, and Sync.
            let mut b = format!("s{n}\0{text}$1\0").into_bytes();
            b.extend([0, 1]);
            b.extend(20u32.to_be_bytes());
            let mut m = vec![b'P'];
            m.extend((b.len() as u32 + 4).to_be_bytes());
            m.extend(b);
            m.extend([b'S', 0, 0, 0, 4]);
            self.s.write_all(&m).unwrap();
            self.pg_ready().unwrap();
            return n;
        }
        let mut m = vec![0x16];
        m.extend(text.as_bytes());
        m.push(b'?');
        self.send(0, &m);
        let (_, p) = self.packet();
        assert!(p[0] == 0, "prepare: {}", String::from_utf8_lossy(&p));
        for n in [&p[7..9], &p[5..7]] {
            if n != [0, 0] {
                while self.packet().1[0] != 0xfe {}
            }
        }
        u32::from_le_bytes(p[1..5].try_into().unwrap())
    }
    /// One statement with its value, by its handle if there is one.
    fn run(&mut self, held: &Option<[u32; 2]>, which: usize, text: &str, v: u64) -> Result<(), String> {
        let Some(h) = held else { return self.query(&format!("{text}{v}")) };
        if self.pg {
            // Bind the value as a binary bigint, Execute, Sync, in one write.
            let mut b = format!("\0s{}\0", h[which]).into_bytes();
            b.extend([0, 1, 0, 1, 0, 1, 0, 0, 0, 8]);
            b.extend(v.to_be_bytes());
            b.extend([0, 0]);
            let mut m = vec![b'B'];
            m.extend((b.len() as u32 + 4).to_be_bytes());
            m.extend(b);
            m.extend([b'E', 0, 0, 0, 9, 0, 0, 0, 0, 0, b'S', 0, 0, 0, 4]);
            self.s.write_all(&m).unwrap();
            return self.pg_ready();
        }
        let mut m = vec![0x17];
        m.extend(h[which].to_le_bytes());
        // No cursor, once, no NULLs, types given: one bigint.
        m.extend([0, 1, 0, 0, 0, 0, 1, 8, 0]);
        m.extend(v.to_le_bytes());
        self.send(0, &m);
        self.answer()
    }
    fn answer(&mut self) -> Result<(), String> {
        let (_, p) = self.packet();
        match p[0] {
            0 => Ok(()),
            0xff => Err(String::from_utf8_lossy(&p[3..]).into_owned()),
            _ => {
                // The columns, an end, the rows, an end.
                for _ in 0..2 {
                    while self.packet().1[0] != 0xfe {}
                }
                Ok(())
            }
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (pg, port, db, clients, secs, work) = (a[1] == "pg", if a[2].contains(':') { a[2].clone() } else { format!("127.0.0.1:{}", a[2]) }, a[3].clone(), a[4].parse::<usize>().unwrap(), a[5].parse::<f64>().unwrap(), a[6].clone());
    let (stop, adds, gate) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)), Arc::new(Barrier::new(clients + 1)));
    let opened = Arc::new(AtomicU64::new(0));
    // WIRE_ROWS: how many of the members are used, from the first; 1 is one row everyone changes.
    let rows: u64 = std::env::var("WIRE_ROWS").map_or(100_000, |v| v.parse().unwrap());
    let prep = std::env::var("WIRE_PREP").is_ok_and(|v| v == "1");
    let hs: Vec<_> = (0..clients)
        .map(|i| {
            let opened = opened.clone();
            let (stop, adds, gate, db, work, port) = (stop.clone(), adds.clone(), gate.clone(), db.clone(), work.clone(), port.clone());
            std::thread::spawn(move || {
                let mut c = Conn::open(pg, &port, &db);
                let held = prep.then(|| [c.prepare(1, READ), c.prepare(2, ADD)]);
                let mut x = 0x9e3779b97f4a7c15u64.wrapping_mul(i as u64 + 1) ^ std::process::id() as u64;
                let mut pick = || {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    1 + x % rows
                };
                let (mut us, mut n, mut again) = (Vec::<u32>::with_capacity(1 << 16), 0u64, 0u64);
                opened.fetch_add(1, Relaxed);
                gate.wait();
                while !stop.load(Relaxed) {
                    let (m, m2) = (pick(), pick());
                    let team = (m - 1) / 100 + 1;
                    let t = Instant::now();
                    if work == "txn" {
                        let mut run = || {
                            c.query("BEGIN")?;
                            c.run(&held, 1, ADD, m)?;
                            c.run(&held, 1, ADD, m2)?;
                            c.run(&held, 0, READ, team)?;
                            c.query("COMMIT")
                        };
                        match run() {
                            Ok(()) => drop(adds.fetch_add(2, Relaxed)),
                            Err(_) => {
                                again += 1;
                                let _ = c.query("ROLLBACK");
                                continue;
                            }
                        }
                    } else if work == "none" {
                        c.query("SELECT 1").unwrap();
                    } else if work != "add" && if work == "read" { n % 10 != 9 } else { n % 5 == 4 } {
                        c.run(&held, 0, READ, team).unwrap();
                    } else {
                        c.run(&held, 1, ADD, m).unwrap();
                        adds.fetch_add(1, Relaxed);
                    }
                    us.push(t.elapsed().as_micros() as u32);
                    n += 1;
                }
                (us, again, c)
            })
        })
        .collect();
    // With a seventh argument: every connection is open, and nothing is sent
    // until a line comes; and they stay open after the result until another
    // does. So whoever runs this can read what the server used for just that.
    let held = a.get(7).is_some();
    let line = || std::io::stdin().read_line(&mut String::new()).map(drop).unwrap();
    if held {
        while opened.load(Relaxed) < clients as u64 {
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("ready");
        line();
    }
    gate.wait();
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Relaxed);
    let (mut us, mut again, mut open) = (Vec::new(), 0, Vec::new());
    for h in hs {
        let (u, r, c) = h.join().unwrap();
        open.push(c);
        us.extend(u);
        again += r;
    }
    let took = t.elapsed().as_secs_f64();
    us.sort_unstable();
    let at = |q: f64| us[((us.len() - 1) as f64 * q) as usize];
    println!("{{\"per_s\": {:.0}, \"p50_us\": {}, \"p99_us\": {}, \"retries\": {again}, \"adds\": {}}}", us.len() as f64 / took, at(0.5), at(0.99), adds.load(Relaxed));
    if held {
        line();
    }
}
