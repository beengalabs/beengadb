//! The BeengaDB server.
//!
//!   beengad <data file> [port] [--insecure]
//!   beengad --add-user <users file> <name> <rights>     (password on standard input)
//!                              rights: all, read=<tables>;write=<tables>, or db=<database> first to
//!                              keep the account to one database, made at its first login
//!   beengad --remove-user <users file> <name>
//!   beengad --make-keys <key file>                      keys for an encrypted data file
//!   beengad --make-signing-key <seed file>              prints the public key, in hex
//!   beengad --check-pages <page file>                  check every block of a page file, and say what it holds
//!   beengad --head <data file>                          transactions and hash at the end of the log
//!   beengad --sign-head <data file> <seed file> <number>   prints a signed head, in hex
//!   beengad --check-head <data file> <public key hex> <signed head hex>
//!
//! Data in and out, each writing to standard output:
//!   beengad --from-mysql <dump>                         a suggested schema, with notes
//!   beengad --from-mysql <dump> --schema <file> [--drop-unplaced]   the load script
//!   beengad --csv-to-sql <table> <CSV file>             INSERTs; the first line names the columns
//!   beengad --export <data file>                        every table, index, top list and row, as SQL
//!   beengad --export-csv <data file> <table>            one table as CSV
//!
//! The head and export commands read a copy of the data file and never write to it, so
//! they can run while the server does. They take SERVER_KEYS for an encrypted one.
//!
//! Settings, from the environment:
//!   SERVER_BIND=<address>      where to listen (127.0.0.1 by default; 0.0.0.0 for every address).
//!                              Beyond this machine, --insecure also needs SERVER_INSECURE_NETWORK=1
//!   SERVER_USERS=<file>        accounts; without it the server starts only with --insecure
//!   SERVER_TLS_CERT, SERVER_TLS_KEY   PEM files for encrypted connections
//!   SERVER_TLS_GROUPS=hybrid|classical   key exchange; by default the post-quantum hybrid first, then X25519, P-256 and P-384
//!   SERVER_TLS_REQUIRE=1       turn away clients that don't ask for encryption
//!   SERVER_LOG=<file>          note logins, encryption and statements
//!   SERVER_LOCK_WAIT_MS=<n>    how long a statement waits for another connection's transaction
//!   SERVER_GROUP_COMMIT=0      write and sync each commit by itself, under the database's lock; by default
//!                              commits arriving together share one write and one sync, outside it
//!   SERVER_CREWS=<n>           serve connections with n crews: threads that each look after many
//!                              (one for each processor by default, up to 16). 0: a thread for each connection
//!   SERVER_WRITE_CREWS=<n>     connections that mostly write are kept on at most so many of them
//!                              (one for every 2 processors by default, 1 to 8). Where commits
//!                              wait for the disk: on 2, and one more for each 16 past 32
//!   SERVER_SPIN_US=<n>         how long a crew's thread looks for its turn at writing before it sleeps
//!                              (100 by default; 0 with fewer than 4 processors)
//!   SERVER_STATEMENT_MS=<n>    stop a statement that runs longer (error 3024); none by default
//!   SERVER_FOLLOW=<host>:<port>   be a standby of the server there: take every change from it,
//!                              answer reads and refuse writes, until told TAKE OVER
//!   SERVER_FOLLOW_USER, SERVER_FOLLOW_PASSWORD_FILE   an account there with every right
//!   SERVER_FOLLOW_CA=<file>    the certificates to trust (PEM); those browsers do by default
//!   SERVER_ASIDE_DAYS=<n>      how long a database put aside is kept: one the other server dropped, on a standby,
//!                              and one replaced by RESTORE DATABASE (7; 0 for ever)
//!   SERVER_BACKUPS=<folder>    take a backup into it by itself, each in a folder of its own. SHOW BACKUPS
//!                              lists them and says what went wrong
//!   SERVER_BACKUP_HOURS=<n>    how often (24)
//!   SERVER_BACKUP_DAYS=<n>     how long each is kept (7)
//!   SERVER_BACKUP_THEN=<program>   run after each good one, with its folder: to copy it somewhere else
//!   SERVER_MAX_MB=<n>          refuse writes that would take the stored rows past this (error 1114)
//!   SERVER_MAX_CONNECTIONS=<n>      the most connections at once (error 1040); no limit by default
//!   SERVER_ACCOUNT_CONNECTIONS=<n>  the most at once for one account (error 1203); no limit by default
//!   SERVER_HISTORY_MB=<n>      delete old history by itself: once there is more than this of it, and
//!                              more than all rows take, a checked copy of the rows stands for it
//!                              (<data file>.base). Without it, all history is kept
//!   SERVER_LIMITS=<file>       limits of one account's own, a line each: <account> mb=<n> connections=<n>.
//!                              Read again when it changes; those with no line have the server's
//!   SERVER_LOGIN_FAILURES=<n>  failed logins in a row before a name is refused (5); an address, 4 times as many
//!   SERVER_LOGIN_LOCK_SECS=<n> for how long (60)
//!   The accounts file is read again when it changes: rights change without a restart.
//!   SERVER_FLUSH=drive|system|never|later   how hard each commit is pushed to disk (system by default).
//!                              later: answered before it is written, some milliseconds after. What was
//!                              answered since is lost when the server ends, a crash or not
//!   SERVER_ASK_MODEL=<model>   answer ASK with this Claude model (claude-haiku-5-5, ...), through the
//!                              Anthropic API with ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN.
//!                              script:<file> answers from a file of replies instead, for checks
//!   SERVER_ASK_EFFORT=low|medium|high   how hard the model thinks (low by default)
//!   SERVER_ASK_CAPS=<n>,<rows> questions a day for each account, and the most rows a question's
//!                              SQL may read by EXPLAIN's count (100 and 1,000,000 by default)
//!   SERVER_KEYS=<key file>     the data file's keys (X25519 + ML-KEM-768, AES-256-GCM). Needed
//!                              unless SERVER_PLAIN_FILE=1 or --insecure: encryption is on by default.
//!                              The page file is sealed with the same keys
//!   SERVER_PAGES=<file>|off    the page file checkpoints write, so a restart replays only the log
//!                              after the last one (<data file>.pages by default)
//!   SERVER_PAGE_CACHE_MB=<n>   memory for blocks read from the page file (64 by default)
//!   SERVER_PAGE_CHECK_MB=<n>   a page file up to this size is checked whole at every start (64 by default)
//!   SERVER_CHECKPOINT_EVERY=<n>   checkpoint once this many entries have changed (0 for only on
//!                              CHECKPOINT). By default 200,000, and with a page cache of
//!                              more than 250 MB 800 for each MB of it, up to 2,000,000
//!
//!   SERVER_LOG_PART_MB=<n>     at a checkpoint, once the data file holds this much, go on in
//!                              a new one and keep the old in <data file>.parts (64 by default;
//!                              0 for never)
//!
//!   beengad --backup <data file> <folder>       copy every database while the server runs, and open the
//!                              copy to see that it is whole. The same folder again: only what is new
//!   beengad --backup-dated <data file> <folder> <days>   the same into a new folder with the time for its
//!                              name, whole by itself; those older than so many days are deleted
//!   beengad --check-backup <folder>             open a backup and see that it is whole
//!                              (one database, while the server runs: RESTORE DATABASE shop FROM '<backup>' [AS other])
//!   beengad --restore <folder> <data file>      put a backup back, where nothing is yet
//!   beengad --whole-log <data file> <new file>   the log from all its parts in one file,
//!                              which versions before parts can open too. Stop the server first
//!
//! The data file holds the main database, `beenga`. CREATE DATABASE makes
//! others, each in <data file>.databases/<name>/ with its own data file and
//! page file, encrypted with the same keys and held to the same limits.
use beenga_engine::base::{self, Look, Story};
use beenga_engine::log::{Disk, Medium, Recovery};
use beenga_engine::sealed::{is_sealed, Keys, Sealed, HEADER_LEN, MAGIC};
use beenga_engine::server::{accounts, ask, standby, Server, Tls};
use beenga_engine::signed::{Head, PublicKey, SignedHead, Signer};
use beenga_engine::db::Paging;
use beenga_engine::pages;
use beenga_engine::port;
use beenga_engine::{Db, Flush};
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;

fn fail(m: impl std::fmt::Display) -> ! {
    eprintln!("beengad: {m}");
    std::process::exit(1)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn unhex(t: &str) -> Vec<u8> {
    let t = t.trim();
    if t.len() % 2 != 0 {
        fail("hex has an even number of digits");
    }
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).unwrap_or_else(|_| fail("not hex"))).collect()
}

fn keys() -> Option<Keys> {
    std::env::var("SERVER_KEYS").ok().map(|f| Keys::read_file(std::path::Path::new(&f)).unwrap_or_else(|e| fail(format!("{f}: {e}"))))
}

/// The data file, encrypted or not as the keys say. A file of the other
/// kind is refused. With a page file, only the log after its checkpoint is read.
fn open_data(path: &str, pages: &str, flush: Flush, keys: Option<&Keys>) -> Result<(Db, Recovery), String> {
    let p = std::path::Path::new(path).to_path_buf();
    let mut disk = Disk::open(&p, flush).map_err(|e| e.to_string())?;
    let head = disk.head(HEADER_LEN).map_err(|e| e.to_string())?;
    let sealed = match keys {
        None if is_sealed(&head) => return Err("this file is encrypted: give its key file in SERVER_KEYS".into()),
        None => false,
        Some(_) if head.len() < HEADER_LEN && MAGIC.starts_with(&head[..head.len().min(8)]) || is_sealed(&head) => true,
        Some(_) => return Err("this file isn't encrypted, and SERVER_KEYS is set: an existing file isn't encrypted in place".into()),
    };
    drop(disk);
    let kb = keys.map(|k| k.to_bytes());
    let medium = move |hint: Option<&[u8]>| -> std::io::Result<Box<dyn Medium + Send>> {
        let disk = Disk::open(&p, flush)?;
        Ok(match (&kb, hint) {
            (Some(kb), Some(h)) if sealed => Box::new(Sealed::open_at(disk, &Keys::from_bytes(kb)?, h)?),
            (Some(kb), _) if sealed => Box::new(Sealed::open_or_create(disk, &Keys::from_bytes(kb)?)?),
            _ => Box::new(disk),
        })
    };
    if pages == "off" {
        return Db::open_on(medium(None).map_err(|e| e.to_string())?).map_err(|e| e.to_string());
    }
    let num = |name: &str, default: u64| -> u64 { std::env::var(name).map(|v| v.parse().unwrap_or_else(|_| fail(format!("{name} is a number")))).unwrap_or(default) };
    let mut paging = Paging::new(pages);
    paging.base = Some(format!("{path}.base").into());
    paging.cache = num("SERVER_PAGE_CACHE_MB", 64) as usize * (1 << 20);
    paging.check = (num("SERVER_PAGE_CHECK_MB", 64) as u64).saturating_mul(1 << 20);
    paging.every = num("SERVER_CHECKPOINT_EVERY", Paging::every_for(paging.cache));
    let part = std::env::var("SERVER_LOG_PART_MB").map_or(64.0, |v| v.parse::<f64>().ok().filter(|n| *n >= 0.0).unwrap_or_else(|| fail("SERVER_LOG_PART_MB is a number, 0 for never")));
    paging.part = (part * 1048576.0) as u64;
    if let Some(k) = keys {
        paging.keys = pages::Keys::sealed(Keys::from_bytes(&k.to_bytes()).map_err(|e| e.to_string())?);
    }
    let (db, rec) = Db::open_paged(paging, medium).map_err(|e| e.to_string())?;
    match db.page_note() {
        Some(n) => eprintln!("beengad: {path}: {n}"),
        None if db.cache_use().is_some() => eprintln!("beengad: {path}: opened from the page file, {} transactions replayed after it", db.replayed()),
        None => {}
    }
    Ok((db, rec))
}

/// What every database is opened with.
#[derive(Clone)]
struct Opening {
    flush: Flush,
    keys: Option<Vec<u8>>,
    pages_off: bool,
    size_limit: Option<u64>,
    time_limit: Option<std::time::Duration>,
}

impl Opening {
    fn open(&self, path: &str, pages: &str) -> Result<(Db, Recovery), String> {
        let keys = self.keys.as_ref().map(|k| Keys::from_bytes(k)).transpose().map_err(|e| e.to_string())?;
        let pages = if self.pages_off { "off" } else { pages };
        let (mut db, rec) = open_data(path, pages, self.flush, keys.as_ref())?;
        if let Some(b) = self.size_limit {
            db.set_size_limit(Some(b));
        }
        db.set_time_limit(self.time_limit);
        if rec.dropped_tail_bytes > 0 {
            eprintln!("beengad: cut {} bytes of an unfinished last write off {path}", rec.dropped_tail_bytes);
        }
        Ok((db, rec))
    }
}

/// Databases made with CREATE DATABASE: each in a folder of its own,
/// `<data file>.databases/<name>/`, holding its data file and page file.
struct Folders {
    dir: std::path::PathBuf,
    /// The main database's data file and page file.
    main: (String, String),
    /// This program, to bring a database out of a backup in a process of its own.
    program: std::path::PathBuf,
    opening: Opening,
}

/// No database can have this name.
const MAIN_ASIDE: &str = "-main";

impl Folders {
    fn beside(&self, end: &str) -> std::path::PathBuf {
        let mut to = self.dir.as_os_str().to_owned();
        to.push(end);
        to.into()
    }
    /// A place for a database put aside now.
    fn aside(&self, name: &str) -> Result<std::path::PathBuf, String> {
        let to = self.beside("-aside");
        std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        // Its name says when: see `forget_aside`.
        let now = beenga_engine::backup::stamp(std::time::SystemTime::now());
        Ok((1..).map(|i| to.join(if i == 1 { format!("{name}.{now}") } else { format!("{name}.{now}.{i}") })).find(|p| !p.exists()).expect("one is free"))
    }
    /// Another main database was taking this one's place when the server stopped.
    fn finish_main(&self) -> Result<(), String> {
        let coming = self.beside("-coming");
        if !base::is_half_way(&coming) {
            return Ok(());
        }
        self.main_in_place(&coming, &self.aside(MAIN_ASIDE)?)
    }
    fn main_in_place(&self, coming: &std::path::Path, aside: &std::path::Path) -> Result<(), String> {
        // A page file kept elsewhere is of the one that goes. It can be made again.
        let pages = std::path::Path::new(&self.main.1);
        if self.main.1 != format!("{}.pages", self.main.0) && pages.exists() {
            std::fs::rename(pages, format!("{}.set-aside", self.main.1)).map_err(|e| format!("{}: {e}", self.main.1))?;
        }
        base::put_in_place(self.main.0.as_ref(), coming, aside).map_err(|e| format!("{}: {e}", self.main.0))
    }
}

impl beenga_engine::server::Store for Folders {
    fn names(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut v: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().join("data").is_file())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| beenga_engine::server::base_name(n).as_deref() == Ok(n.as_str()))
            .collect();
        v.sort();
        v
    }
    fn open(&self, name: &str, create: bool) -> Result<Option<Db>, String> {
        let folder = self.dir.join(name);
        let data = folder.join("data");
        if !data.is_file() {
            if !create {
                return Ok(None);
            }
            std::fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        }
        let path = data.to_string_lossy().to_string();
        let (db, _) = self.opening.open(&path, &format!("{path}.pages"))?;
        Ok(Some(db))
    }
    fn remove(&self, name: &str) -> Result<(), String> {
        let folder = self.dir.join(name);
        std::fs::remove_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))
    }
    fn put_aside(&self, name: &str) -> Result<(), String> {
        let place = self.aside(name)?;
        eprintln!("beengad: {name} is put aside, in {}", place.display());
        std::fs::rename(self.dir.join(name), &place).map_err(|e| format!("{}: {e}", place.display()))
    }
    fn bring(&self, backup: &std::path::Path, name: Option<&str>) -> Result<std::path::PathBuf, String> {
        let to = self.beside("-coming");
        // One at a time: what is there was left by one that was stopped.
        if to.exists() {
            std::fs::remove_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        }
        let mut c = std::process::Command::new(&self.program);
        c.arg("--bring").arg(backup).arg(&to);
        c.args(name);
        beenga_engine::server::backups::run(&mut c)?;
        Ok(to)
    }
    fn settle(&self, place: &std::path::Path, name: &str) -> Result<(), String> {
        let to = self.dir.join(name);
        let why = |e: std::io::Error| format!("{}: {e}", to.display());
        beenga_engine::backup::mark_put_back(place, std::time::SystemTime::now()).map_err(why)?;
        self.install(place, Some(name))
    }
    fn coming(&self) -> Result<(std::path::PathBuf, Look), String> {
        let to = self.beside("-coming");
        if to.exists() {
            std::fs::remove_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        }
        std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        Ok((to, Look(self.opening.keys.clone())))
    }
    fn open_main(&self) -> Result<Db, String> {
        self.finish_main()?;
        self.opening.open(&self.main.0, &self.main.1).map(|x| x.0)
    }
    fn install(&self, place: &std::path::Path, name: Option<&str>) -> Result<(), String> {
        let Some(name) = name else {
            let aside = self.aside(MAIN_ASIDE)?;
            eprintln!("beengad: {} is put aside, in {}", self.main.0, aside.display());
            return self.main_in_place(place, &aside);
        };
        let to = self.dir.join(name);
        let why = |e: std::io::Error| format!("{}: {e}", to.display());
        std::fs::create_dir_all(&self.dir).map_err(why)?;
        if to.exists() {
            self.put_aside(name)?;
        }
        std::fs::rename(place, &to).map_err(why)?;
        beenga_engine::backup::sync_folder(&self.dir).map_err(why)
    }
}

fn look() -> Look {
    Look(keys().map(|k| k.to_bytes()))
}

/// The history in a data file, from where it begins. Nothing is written to the file.
fn read_copy(path: &str) -> Story {
    base::story(std::path::Path::new(path), &look()).unwrap_or_else(|e| fail(format!("{path}: {e}")))
}

/// The database in a copy of the data file, in memory: the file isn't
/// written, so this can run while the server does.
fn open_copy(path: &str) -> Db {
    base::look_at(std::path::Path::new(path), &look()).unwrap_or_else(|e| fail(format!("{path}: {e}")))
}

fn read_text(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{path}: {e}")))
}

/// Data in and out. None if the arguments are for something else.
fn port_command(args: &[String]) -> Option<()> {
    let arg = |i: usize, what: &str| args.get(i).cloned().unwrap_or_else(|| fail(format!("missing {what}")));
    let flag = |f: &str| args.iter().position(|a| a == f).map(|i| arg(i + 1, f));
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    match args.get(1).map(String::as_str)? {
        "--from-mysql" => {
            let file = arg(2, "the dump file");
            let bytes = std::fs::read(&file).unwrap_or_else(|e| fail(format!("{file}: {e}")));
            let dump = port::read_mysql_dump(&bytes).unwrap_or_else(|e| fail(format!("{file}: {e}")));
            match flag("--schema") {
                None => out.write_all(port::suggestion_text(&dump).as_bytes()).unwrap_or_else(|e| fail(e)),
                Some(s) => {
                    let drop = args.iter().any(|a| a == "--drop-unplaced");
                    let said = port::load_script(&dump, &read_text(&s), drop, &mut out).unwrap_or_else(|e| fail(e));
                    eprintln!("beengad: load script for {}", said.join(", "));
                }
            }
        }
        "--csv-to-sql" => {
            let (table, file) = (arg(2, "the table"), arg(3, "the CSV file"));
            let n = port::csv_to_sql(&table.to_lowercase(), &read_text(&file), &mut out).unwrap_or_else(|e| fail(format!("{file}: {e}")));
            eprintln!("beengad: {n} rows for {table}");
        }
        "--whole-log" => {
            let (from, to) = (arg(2, "the data file"), arg(3, "a file to make"));
            let bytes = beenga_engine::parts::read_whole(std::path::Path::new(&from)).unwrap_or_else(|e| fail(format!("{from}: {e}")));
            let mut open = std::fs::OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
            let made = open.open(&to).and_then(|mut f| f.write_all(&bytes).and_then(|()| f.sync_all()));
            made.unwrap_or_else(|e| fail(format!("{to}: {e}")));
            eprintln!("{to}: the whole log, {} bytes", bytes.len());
        }
        "--export" => {
            let mut db = open_copy(&arg(2, "the data file"));
            let said = port::export_sql(&mut db, &mut out).unwrap_or_else(|e| fail(e));
            eprintln!("beengad: exported {}", said.join(", "));
        }
        "--export-csv" => {
            let mut db = open_copy(&arg(2, "the data file"));
            let table = arg(3, "the table").to_lowercase();
            let n = port::export_csv(&mut db, &table, &mut out).unwrap_or_else(|e| fail(e));
            eprintln!("beengad: {n} rows of {table}");
        }
        _ => return None,
    }
    out.flush().unwrap_or_else(|e| fail(e));
    Some(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if port_command(&args).is_some() {
        return;
    }
    let arg = |i: usize, what: &str| args.get(i).cloned().unwrap_or_else(|| fail(format!("missing {what}")));
    match args.get(1).map(String::as_str) {
        Some("--make-keys") => {
            let f = arg(2, "the key file");
            Keys::make_file(std::path::Path::new(&f)).unwrap_or_else(|e| fail(format!("{f}: {e}")));
            return println!("keys in {f}, readable by you alone. Keep a copy somewhere else: without it the data can't be read");
        }
        Some("--make-signing-key") => {
            let f = arg(2, "the seed file");
            let s = Signer::generate().unwrap_or_else(|e| fail(e));
            s.save_seed(std::path::Path::new(&f)).unwrap_or_else(|e| fail(format!("{f}: {e}")));
            return println!("{}", hex(s.public().as_bytes()));
        }
        Some("--check-pages") => {
            let f = arg(2, "the page file");
            let k = match keys() {
                Some(k) => pages::Keys::sealed(k),
                None => pages::Keys::plain(),
            };
            let o = pages::Opened::open(std::path::Path::new(&f), &k, 1 << 20, u64::MAX).unwrap_or_else(|e| fail(format!("{f}: {e}")));
            let (live, dead) = o.file.pages();
            return println!("{f}: {} bytes, {live} pages in use and {dead} free, every block checks; runs: {}", o.file.size(), o.names().join(", "));
        }
        Some(what @ ("--backup" | "--backup-dated" | "--check-backup" | "--restore" | "--bring")) => {
            use beenga_engine::backup;
            let path = |i: usize, what: &str| std::path::PathBuf::from(arg(i, what));
            let reads = look();
            let r = match what {
                "--backup" => backup::backup(&path(2, "the data file"), &path(3, "a folder for the backup"), &reads),
                "--backup-dated" => {
                    let days = arg(4, "how many days each is kept").parse().unwrap_or_else(|_| fail("the days are a whole number"));
                    backup::dated(&path(2, "the data file"), &path(3, "a folder for the backups"), days, std::time::SystemTime::now(), &reads).map(|(place, kept, gone)| {
                        gone.iter().for_each(|g| println!("deleted {}: older than {days} days", g.display()));
                        println!("{}", place.display());
                        kept
                    })
                }
                "--restore" => backup::restore(&path(2, "the backup's folder"), &path(3, "the data file to make"), &reads),
                "--bring" => backup::bring(&path(2, "the backup's folder"), std::env::args().nth(4).as_deref(), &path(3, "a new folder"), &reads).map(|k| vec![k]),
                _ => backup::check_backup(&path(2, "the backup's folder"), &reads),
            };
            for k in r.unwrap_or_else(|e| fail(e)) {
                let copied = if what.starts_with("--backup") { format!(", {} bytes copied", k.copied) } else { String::new() };
                println!("{}: {} transactions, {} tables, {} rows{copied}: opened and whole", k.name.as_deref().unwrap_or("beenga"), k.transactions, k.tables, k.rows);
            }
            if reads.0.is_some() && what.starts_with("--backup") {
                println!("it is encrypted, and the key file isn't in it: without that file no one can read it. Keep a copy somewhere else");
            }
            return;
        }
        Some("--make-base") => {
            let (data, pages) = (arg(2, "the data file"), arg(3, "its page file"));
            let made = base::make(data.as_ref(), pages.as_ref(), &look()).unwrap_or_else(|e| fail(e));
            return println!("{}", if made { "made" } else { "nothing to do" });
        }
        Some("--head") => {
            let story = read_copy(&arg(2, "the data file"));
            return println!("{}\t{}", story.transactions(), hex(&story.head_at(story.transactions()).expect("the last")));
        }
        Some("--sign-head") => {
            let story = read_copy(&arg(2, "the data file"));
            let n: u64 = arg(4, "the number of this signed head").parse().unwrap_or_else(|_| fail("the number is 0, 1, 2, ..."));
            let mut s = Signer::load_seed(std::path::Path::new(&arg(3, "the seed file")), n).unwrap_or_else(|e| fail(e));
            let head = Head { entries: story.transactions(), hash: story.head_at(story.transactions()).expect("the last") };
            return println!("{}", hex(&s.sign(&head).to_bytes()));
        }
        Some("--check-head") => {
            let story = read_copy(&arg(2, "the data file"));
            let key = PublicKey::from_bytes(&unhex(&arg(3, "the public key"))).unwrap_or_else(|e| fail(format!("public key: {e:?}")));
            let signed = SignedHead::from_bytes(&unhex(&arg(4, "the signed head"))).unwrap_or_else(|e| fail(format!("signed head: {e:?}")));
            if let Err(e) = signed.check(&key) {
                fail(format!("the signature doesn't check: {e:?}"));
            }
            let (n, all) = (signed.head.entries, story.transactions());
            if n < story.before {
                fail(format!("signed, but it can't be told whether this file's history passes through it: the history of the first {} transactions was deleted, and the head is at {n}", story.before));
            }
            if story.head_at(n) != Some(signed.head.hash) {
                fail(format!("signed, but this data file's history doesn't pass through it: {all} transactions here, the head is at {n}"));
            }
            return println!("signed head {} checks, and this file's history passes through it ({n} of {all} transactions)", signed.number);
        }
        _ => {}
    }
    if args.get(1).map(String::as_str) == Some("--remove-user") {
        let (Some(file), Some(name)) = (args.get(2), args.get(3)) else { fail("beengad --remove-user <file> <name>") };
        match accounts::remove_user(file, name) {
            Ok(()) => return println!("{name} is out of {file}; a running server ends its connections at their next statement"),
            Err(why) => fail(why),
        }
    }
    if args.get(1).map(String::as_str) == Some("--add-user") {
        let (Some(file), Some(name), Some(rights)) = (args.get(2), args.get(3), args.get(4)) else {
            fail("beengad --add-user <file> <name> <rights>, password on standard input. Rights: all, or read=<tables>;write=<tables>")
        };
        match accounts::add_user(file, name, rights) {
            Ok(()) => return println!("{name} is in {file}"),
            Err(why) => fail(why),
        }
    }
    let insecure = args.iter().any(|a| a == "--insecure");
    let rest: Vec<&String> = args.iter().skip(1).filter(|a| !a.starts_with("--")).collect();
    let Some(path) = rest.first() else { fail("beengad <data file> [port] [--insecure]") };
    let port: u16 = rest.get(1).map_or(4406, |p| p.parse().unwrap_or_else(|_| fail("the port is a number")));
    let env = |k: &str| std::env::var(k).ok();
    let bind = env("SERVER_BIND").unwrap_or_else(|| "127.0.0.1".into());
    let loopback = bind.parse::<std::net::IpAddr>().map(|a| a.is_loopback()).unwrap_or(bind == "localhost");
    if insecure && !loopback && env("SERVER_INSECURE_NETWORK").as_deref() != Some("1") {
        fail(format!(
            "SERVER_BIND={bind} with --insecure: anyone who can reach this address could connect, with no password. \
             Give accounts (SERVER_USERS), or set SERVER_INSECURE_NETWORK=1 if only this machine can reach it (a container published on 127.0.0.1)"
        ));
    }
    let flush = match env("SERVER_FLUSH").as_deref() {
        Some("drive") => Flush::Drive,
        Some("never") => Flush::Never,
        Some("later") => Flush::Later,
        None | Some("system") => Flush::System,
        Some(other) => fail(format!("SERVER_FLUSH={other}: drive, system, never or later")),
    };
    let tls = env("SERVER_TLS_CERT").map(|cert| {
        let key = env("SERVER_TLS_KEY").unwrap_or_else(|| fail("SERVER_TLS_KEY goes with SERVER_TLS_CERT"));
        Tls::from_files(&cert, &key, env("SERVER_TLS_GROUPS").as_deref(), env("SERVER_TLS_REQUIRE").as_deref() == Some("1")).unwrap_or_else(|e| fail(e))
    });
    let users = env("SERVER_USERS").map(|f| accounts::Users::load(&f).unwrap_or_else(|e| fail(e)));
    if users.is_some() && tls.is_none() {
        fail("SERVER_USERS needs SERVER_TLS_CERT and SERVER_TLS_KEY: a password is only taken over an encrypted connection");
    }
    if users.is_none() && !insecure {
        fail("no SERVER_USERS: anyone could connect. Give accounts, or start with --insecure for a test on this machine");
    }
    let keys = keys();
    if keys.is_none() && !insecure && std::env::var("SERVER_PLAIN_FILE").as_deref() != Ok("1") {
        fail("no SERVER_KEYS: the data file is kept encrypted unless you say otherwise. Make keys with --make-keys, or set SERVER_PLAIN_FILE=1 to keep it plain");
    }
    let number = |k: &str| env(k).map(|v| v.parse::<u64>().unwrap_or_else(|_| fail(format!("{k} is a whole number"))));
    let opening = Opening {
        flush,
        keys: keys.as_ref().map(|k| k.to_bytes()),
        pages_off: env("SERVER_PAGES").as_deref() == Some("off"),
        size_limit: number("SERVER_MAX_MB").map(|mb| mb << 20),
        time_limit: number("SERVER_STATEMENT_MS").map(std::time::Duration::from_millis),
    };
    let main_pages = env("SERVER_PAGES").unwrap_or_else(|| format!("{path}.pages"));
    // Where this program is, even once another took its name.
    let program: std::path::PathBuf = if cfg!(target_os = "linux") { "/proc/self/exe".into() } else { std::env::current_exe().unwrap_or_else(|e| fail(e)) };
    let folders = Folders { dir: std::path::PathBuf::from(format!("{path}.databases")), main: (path.to_string(), main_pages.clone()), program: program.clone(), opening: opening.clone() };
    folders.finish_main().unwrap_or_else(|e| fail(e));
    let (db, rec) = opening.open(path, &main_pages).unwrap_or_else(|e| fail(format!("{path}: {e}")));
    if let Some(limit) = opening.size_limit {
        let now = db.data_bytes().unwrap_or(0);
        eprintln!("beengad: rows take about {:.1} MB of the {} MB allowed (each database has its own limit)", now as f64 / 1048576.0, limit >> 20);
    }
    let (pages_off, program_for_history) = (opening.pages_off, program.clone());
    let mut server = Server::new(db, tls, users);
    server.store = Some(Box::new(folders));
    server.log = env("SERVER_LOG");
    if let Some(f) = env("SERVER_USERS") {
        server.watch_users(&f);
    }
    // Group commit, unless told not to: commits that arrive together share one
    // write to the log and one sync, made after the database's lock is let go.
    if env("SERVER_GROUP_COMMIT").as_deref() != Some("0") && server.group_commit() {
        eprintln!("beengad: group commit: commits that arrive together share one write and one sync");
    }
    server.max_conns = number("SERVER_MAX_CONNECTIONS").map(|n| n as usize);
    server.max_account_conns = number("SERVER_ACCOUNT_CONNECTIONS").map(|n| n as usize);
    if let Some(n) = number("SERVER_LOGIN_FAILURES") {
        server.login_failures = n.max(1) as u32;
    }
    if let Some(s) = number("SERVER_LOGIN_LOCK_SECS") {
        server.login_lock = std::time::Duration::from_secs(s);
    }
    if let Some(ms) = env("SERVER_LOCK_WAIT_MS") {
        server.lock_wait = std::time::Duration::from_millis(ms.parse().unwrap_or_else(|_| fail("SERVER_LOCK_WAIT_MS is a number")));
    }
    if let Some(model) = env("SERVER_ASK_MODEL") {
        let effort = env("SERVER_ASK_EFFORT").unwrap_or_else(|| "low".into());
        server.model = Some(if let Some(file) = model.strip_prefix("script:") {
            // Replies read from a file, one JSON object a line, in order: for checks, no network.
            let text = std::fs::read_to_string(file).unwrap_or_else(|e| fail(format!("{file}: {e}")));
            let replies: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            Arc::new(ask::Scripted::new(&replies))
        } else {
            Arc::new(ask::Anthropic::from_env(&model, &effort).unwrap_or_else(|e| fail(e)))
        });
    }
    if let Some(c) = env("SERVER_ASK_CAPS") {
        let parts: Vec<u64> = c.split(',').map(|p| p.trim().parse().unwrap_or_else(|_| fail("SERVER_ASK_CAPS is <questions a day>,<rows a question>"))).collect();
        if parts.len() != 2 {
            fail("SERVER_ASK_CAPS is <questions a day>,<rows a question>");
        }
        server.caps = ask::Caps { per_day: parts[0], rows: parts[1] };
    }
    let limited = env("SERVER_LIMITS").map(|f| server.watch_limits(&f).unwrap_or_else(|e| fail(e))).is_some();
    let mut follows = false;
    if let Some(to) = env("SERVER_FOLLOW") {
        let Some((host, port)) = to.rsplit_once(':').and_then(|(h, p)| Some((h.to_string(), p.parse().ok()?))) else { fail("SERVER_FOLLOW is <host>:<port>") };
        let password = env("SERVER_FOLLOW_PASSWORD_FILE").map(|f| std::fs::read_to_string(&f).unwrap_or_else(|e| fail(format!("{f}: {e}"))).trim_end_matches(['\n', '\r']).to_string());
        let near = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback());
        if password.is_none() && !(insecure && near) {
            fail("SERVER_FOLLOW needs SERVER_FOLLOW_USER and SERVER_FOLLOW_PASSWORD_FILE: an account with every right there");
        }
        if env("SERVER_GROUP_COMMIT").as_deref() == Some("0") {
            fail("SERVER_FOLLOW needs group commit: leave SERVER_GROUP_COMMIT out");
        }
        let tls = password.is_some().then(|| standby::Leader::trust(env("SERVER_FOLLOW_CA").as_deref()).unwrap_or_else(|e| fail(e)));
        let leader = standby::Leader { host, port, user: env("SERVER_FOLLOW_USER").unwrap_or_else(|| "root".into()), password: password.unwrap_or_default(), tls, marker: format!("{path}.took-over").into() };
        follows = server.stand_by(leader);
        if !follows {
            eprintln!("beengad: SERVER_FOLLOW is set, but this server took over before: it follows no one and takes writes ({path}.took-over)");
        }
    }
    if let Some(folder) = env("SERVER_BACKUPS") {
        let days = number("SERVER_BACKUP_DAYS").unwrap_or(7);
        let hours = number("SERVER_BACKUP_HOURS").unwrap_or(24);
        if days == 0 || hours == 0 {
            fail("SERVER_BACKUP_DAYS and SERVER_BACKUP_HOURS are at least 1");
        }
        // For checks, which can't wait an hour.
        let every = number("SERVER_BACKUP_SECS").unwrap_or(hours * 3600);
        server.backups = Some(beenga_engine::server::backups::Backups {
            data: path.into(),
            folder: folder.into(),
            every: std::time::Duration::from_secs(every),
            days,
            then: env("SERVER_BACKUP_THEN").map(Into::into),
            program,
            again: std::time::Duration::from_secs(600.min(every)),
            now: Default::default(),
        });
    }
    if let Some(most) = number("SERVER_HISTORY_MB") {
        if pages_off {
            fail("SERVER_HISTORY_MB needs a page file: leave SERVER_PAGES=off out");
        }
        // For checks, which can't wait.
        let secs = std::time::Duration::from_secs_f64(env("SERVER_HISTORY_SECS").map_or(60.0, |v| v.parse().ok().filter(|n| (0.01..1e6).contains(n)).unwrap_or_else(|| fail("SERVER_HISTORY_SECS is a number of seconds"))));
        server.history = Some(beenga_engine::server::history::History { data: path.into(), pages: main_pages.clone().into(), most: most << 20, every: secs, again: secs * 10, look: Look(keys.as_ref().map(|k| k.to_bytes())), program: program_for_history });
    }
    let aside = std::path::PathBuf::from(format!("{path}.databases-aside"));
    let aside_days = number("SERVER_ASIDE_DAYS").unwrap_or(7);
    if aside_days > 0 {
        std::thread::spawn(move || loop {
            match beenga_engine::backup::forget_aside(&aside, aside_days, std::time::SystemTime::now()) {
                Ok(l) => l.iter().for_each(|n| eprintln!("beengad: {n}, put aside, is deleted: older than {aside_days} days")),
                Err(e) => eprintln!("beengad: {e}"),
            }
            std::thread::sleep(std::time::Duration::from_secs(3600));
        });
    }
    let server = Arc::new(server);
    if limited {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.keep_limits());
    }
    if server.history.is_some() {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.keep_history());
    }
    if server.backups.is_some() {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.keep_backups());
    }
    if follows {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.follow());
    }
    let listener = TcpListener::bind((bind.as_str(), port)).unwrap_or_else(|e| fail(format!("{bind}:{port}: {e}")));
    println!("listening on {bind}:{port}, {} transactions read from {path}{}", rec.transactions, if keys.is_some() { " (encrypted)" } else { "" });
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (crews, few, spin) = beenga_engine::server::crew::fitting(std::thread::available_parallelism().map_or(1, |n| n.get()));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(n) = Some(number("SERVER_CREWS").unwrap_or(crews as u64)).filter(|n| *n > 0) {
        let few = number("SERVER_WRITE_CREWS").map_or(few, |n| n as usize);
        let spin = std::time::Duration::from_micros(number("SERVER_SPIN_US").unwrap_or(spin));
        let crews = beenga_engine::server::crew::Crews::new(server, n as usize, few, spin);
        for stream in listener.incoming().flatten() {
            let crews = Arc::clone(&crews);
            std::thread::spawn(move || crews.serve(stream));
        }
        return;
    }
    for stream in listener.incoming().flatten() {
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = server.serve(stream);
        });
    }
}

#[global_allocator]
static MEMORY: beenga_engine::alloc::Small = beenga_engine::alloc::Small;
