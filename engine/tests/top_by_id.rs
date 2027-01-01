//! A query sorted first on its first table's id, with a LIMIT, stops when it
//! has enough rows. Its rows are those the whole query gives, cut to the LIMIT.

use beenga_engine::db::Paging;
use beenga_engine::log::{Disk, Mem};
use beenga_engine::*;

fn ok(d: &mut Db, s: &str) -> Output {
    d.execute_all(s).unwrap_or_else(|e| panic!("{s}: {e}")).pop().unwrap()
}

fn lines(d: &mut Db, q: &str) -> Vec<String> {
    ok(d, q).rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}

fn plan(d: &mut Db, q: &str) -> String {
    lines(d, &format!("EXPLAIN {q}")).join("\n")
}

/// Rows read, as EXPLAIN ANALYZE counts them.
fn read(d: &mut Db, q: &str) -> u64 {
    let l = lines(d, &format!("EXPLAIN ANALYZE {q}"));
    let last = l.last().unwrap();
    last.split(" rows given, ").nth(1).and_then(|x| x.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{last}"))
}

const STOPS: &str = "stops when it has enough";

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Members, their posts (some pointing at another post, some removed, so ids
/// have gaps), likes on posts, and notes stored under their member.
fn fill(d: &mut Db, posts: u64) {
    ok(
        d,
        "CREATE TABLE member (name VARCHAR(20), lead INT);
         CREATE TABLE post (pid BIGINT AUTO_INCREMENT PRIMARY KEY, uid INT NOT NULL, status INT NOT NULL, refid BIGINT, body VARCHAR(40), KEY p_uid (uid), KEY p_status (status));
         CREATE TABLE likes (post_id BIGINT NOT NULL, who INT NOT NULL, KEY l_post (post_id));
         CREATE TABLE note IN member (txt VARCHAR(20), stars INT)",
    );
    let mut r = Rng(0x9E3779B97F4A7C15);
    for m in 0..40 {
        ok(d, &format!("INSERT INTO member (name, lead) VALUES ('m{m}', {})", if m % 7 == 0 { "9".to_string() } else if m % 5 == 0 { "NULL".to_string() } else { (m % 3).to_string() }));
    }
    for i in 0..posts {
        let refid = if r.below(9) == 0 && i > 0 { (1 + r.below(i)).to_string() } else { "NULL".into() };
        ok(d, &format!("INSERT INTO post (uid, status, refid, body) VALUES ({}, {}, {refid}, 'b{}')", 1 + r.below(44), [1, 3, 3, 3, 5, 99][r.below(6) as usize], r.below(6)));
        for _ in 0..r.below(4) {
            ok(d, &format!("INSERT INTO likes (post_id, who) VALUES ({}, {})", i + 1, 1 + r.below(40)));
        }
        if i % 3 == 0 {
            ok(d, &format!("INSERT INTO note (member_id, txt, stars) VALUES ({}, 't{}', {})", 1 + r.below(40), r.below(5), r.below(4)));
        }
    }
    for _ in 0..posts / 8 {
        ok(d, &format!("DELETE FROM post WHERE pid = {}", 1 + r.below(posts)));
    }
}

/// Queries with ORDER BY but no LIMIT. The id comes first in each ORDER BY; the
/// keys after it settle every tie, so the rows have one order only.
fn queries() -> Vec<(&'static str, bool)> {
    let mut v = Vec::new();
    for dir in ["DESC", "ASC"] {
        for (q, stops) in [
            // One table.
            ("SELECT pid, body FROM post ORDER BY pid {D}", true),
            ("SELECT pid, body FROM post WHERE status < 4 AND refid IS NULL ORDER BY pid {D}", true),
            ("SELECT body FROM post WHERE body = 'b2' ORDER BY pid {D}", true),
            ("SELECT pid FROM post WHERE status = 77 ORDER BY pid {D}", false),
            ("SELECT pid, status FROM post WHERE pid < 60 AND status <> 99 ORDER BY pid {D}", true),
            // Joins: inner, then LEFT, as a real app's feed is written.
            ("SELECT m.name, p.pid, p.body FROM post p JOIN member m ON p.uid = m.id WHERE p.status < 4 AND COALESCE(m.lead, 0) <> 9 ORDER BY p.pid {D}", true),
            ("SELECT p.pid, m.name FROM post p LEFT JOIN member m ON p.uid = m.id ORDER BY p.pid {D}", true),
            ("SELECT p.pid, l.who FROM post p JOIN likes l ON l.post_id = p.pid ORDER BY p.pid {D}, l.who, l.id", true),
            ("SELECT p.pid, l.who FROM post p LEFT JOIN likes l ON l.post_id = p.pid WHERE p.status <> 5 ORDER BY p.pid {D}, l.who DESC, l.id", true),
            ("SELECT p.pid, l.who FROM post p LEFT JOIN likes l ON l.post_id = p.pid WHERE p.status = 3 ORDER BY p.pid {D}, l.who DESC, l.id", false),
            ("SELECT p.pid, r.pid FROM post p JOIN post r ON r.refid = p.pid ORDER BY p.pid {D}, r.pid", true),
            ("SELECT p.pid, x.n FROM post p JOIN (SELECT post_id, COUNT(*) AS n FROM likes GROUP BY post_id) x ON x.post_id = p.pid ORDER BY p.pid {D}", true),
            // Grouped on the id, with and without more keys, aggregates and HAVING.
            ("SELECT m.name, p.*, GROUP_CONCAT(DISTINCT l.who ORDER BY l.who) AS whos FROM post p JOIN member m ON p.uid = m.id LEFT JOIN likes l ON l.post_id = p.pid WHERE p.status < 4 AND p.refid IS NULL GROUP BY p.pid ORDER BY p.pid {D}", true),
            ("SELECT p.pid, COUNT(l.id) FROM post p LEFT JOIN likes l ON l.post_id = p.pid GROUP BY p.pid ORDER BY p.pid {D}", true),
            ("SELECT p.pid, m.name, COUNT(l.id) AS n FROM post p JOIN member m ON m.id = p.uid LEFT JOIN likes l ON l.post_id = p.pid GROUP BY p.pid, m.name HAVING COUNT(l.id) >= 2 ORDER BY p.pid {D}", true),
            ("SELECT p.pid AS x, SUM(l.who) FROM post p JOIN likes l ON l.post_id = p.pid GROUP BY p.pid ORDER BY x {D}", true),
            ("SELECT p.pid, p.status FROM post p GROUP BY p.pid ORDER BY 1 {D}", true),
            // A table stored under its owner, read by its own id.
            ("SELECT n.id, n.txt, m.name FROM note n JOIN member m ON m.id = n.member_id WHERE n.stars > 0 ORDER BY n.id {D}", true),
            ("SELECT id, name FROM member ORDER BY id {D}", true),
            // Not this way: another table's id, another key first, DISTINCT, a group across ids, a key found by an index.
            ("SELECT p.pid, m.id FROM post p JOIN member m ON p.uid = m.id ORDER BY m.id {D}, p.pid", false),
            ("SELECT pid, status FROM post ORDER BY status {D}, pid {D}", false),
            ("SELECT DISTINCT pid, body FROM post ORDER BY pid {D}", false),
            ("SELECT uid, MAX(pid) AS top FROM post GROUP BY uid ORDER BY top {D}", false),
            ("SELECT pid FROM post WHERE uid = 7 ORDER BY pid {D}", false),
            ("SELECT pid FROM post WHERE pid IN (3, 9, 27, 81) ORDER BY pid {D}", false),
        ] {
            v.push((Box::leak(q.replace("{D}", dir).into_boxed_str()) as &'static str, stops));
        }
    }
    v
}

fn compare(d: &mut Db, what: &str) -> (usize, usize) {
    let (mut tried, mut stopped) = (0, 0);
    for (q, stops) in queries() {
        let whole = lines(d, q);
        for (limit, offset) in [(1, 0), (3, 0), (20, 0), (5, 7), (17, 40), (1000, 0), (4, 100_000), (0, 0)] {
            let cut = format!("{q} LIMIT {limit} OFFSET {offset}");
            let p = plan(d, &cut);
            assert_eq!(p.contains(STOPS), stops && limit > 0, "{what}: {cut}\n{p}");
            let want: Vec<String> = whole.iter().skip(offset).take(limit).cloned().collect();
            assert_eq!(lines(d, &cut), want, "{what}: {cut}");
            tried += 1;
            stopped += (stops && limit > 0) as usize;
        }
    }
    (tried, stopped)
}

#[test]
fn the_rows_are_the_whole_querys_rows_cut_to_the_limit() {
    let mut d = Db::open_on(Box::new(Mem::default())).unwrap().0;
    fill(&mut d, 400);
    assert_eq!(compare(&mut d, "in memory"), (400, 238));
    // Rows changed in an open transaction are seen by it, in their place.
    ok(&mut d, "BEGIN");
    ok(&mut d, "INSERT INTO post (uid, status, body) VALUES (3, 3, 'new'), (4, 1, 'new2')");
    ok(&mut d, "DELETE FROM post WHERE pid IN (SELECT m FROM (SELECT MAX(pid) - 5 AS m FROM post) x)");
    ok(&mut d, "UPDATE post SET status = 99 WHERE pid % 10 = 3");
    assert_eq!(compare(&mut d, "in a transaction").0, 400);
    assert_eq!(lines(&mut d, "SELECT body FROM post ORDER BY pid DESC LIMIT 2"), ["new2", "new"]);
    ok(&mut d, "ROLLBACK");
    assert_ne!(lines(&mut d, "SELECT body FROM post ORDER BY pid DESC LIMIT 1"), ["new2"]);
    // An empty table, and one row.
    ok(&mut d, "CREATE TABLE lone (v INT)");
    assert!(lines(&mut d, "SELECT id FROM lone ORDER BY id DESC LIMIT 5").is_empty());
    ok(&mut d, "INSERT INTO lone (v) VALUES (8)");
    assert_eq!(lines(&mut d, "SELECT id, v FROM lone ORDER BY id DESC LIMIT 5"), ["1|8"]);
}

#[test]
fn it_reads_few_rows_when_many_pass_and_gives_up_when_few_do() {
    let mut d = Db::open_on(Box::new(Mem::default())).unwrap().0;
    fill(&mut d, 3000);
    let total: u64 = lines(&mut d, "SELECT COUNT(*) FROM post")[0].parse().unwrap();
    assert!(total > 2500);
    // The feed: 20 posts want 20 posts and their members, not every post.
    let feed = "SELECT m.name, p.* FROM post p JOIN member m ON p.uid = m.id LEFT JOIN likes l ON l.post_id = p.pid WHERE p.status < 4 AND p.refid IS NULL AND COALESCE(m.lead, 0) <> 9 GROUP BY p.pid ORDER BY p.pid DESC LIMIT 20";
    assert!(plan(&mut d, feed).contains(STOPS));
    let n = read(&mut d, feed);
    assert!(n < 400, "{n} rows read for 20 posts of {total}");
    assert!(read(&mut d, &feed.replace(" LIMIT 20", "")) > total, "the whole query reads every post");
    assert!(read(&mut d, "SELECT pid FROM post ORDER BY pid LIMIT 5") <= 16);
    // A range on an index that few rows are in: after a while the query runs whole, through the index.
    let two = lines(&mut d, "SELECT pid FROM post WHERE pid IN (10, 11, 12, 1500, 1501, 1502) ORDER BY pid");
    let (low, high) = (two[0].clone(), two[two.len() - 1].clone());
    assert!(low.len() == 2 && high.len() == 4);
    ok(&mut d, &format!("UPDATE post SET status = -5 WHERE pid IN ({low}, {high})"));
    let rare = "SELECT pid FROM post WHERE status < 0 ORDER BY pid DESC LIMIT 2";
    assert!(plan(&mut d, rare).contains("unless few rows pass"), "{}", plan(&mut d, rare));
    assert_eq!(lines(&mut d, rare), [high, low]);
    let n = read(&mut d, rare);
    assert!((2050..2060).contains(&n), "{n}: gave up after 2,048 rows, then 2 through the index");
    // With no index on what is asked, it walks on to the end.
    assert_eq!(lines(&mut d, "SELECT pid FROM post WHERE body = 'nothing' ORDER BY pid DESC LIMIT 2"), Vec::<String>::new());
    // `@v := ...` meets every row, so the query isn't cut short.
    assert!(!plan(&mut d, "SELECT pid, @n := 1 FROM post ORDER BY pid DESC LIMIT 3").contains(STOPS));
}

#[test]
fn the_same_from_a_page_file() {
    let dir = std::env::temp_dir().join(format!("beenga-top-by-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || Db::open_paged(Paging::new(dir.join("db.pages")), |_| Ok(Box::new(Disk::open(&dir.join("db.log"), Flush::Never)?))).unwrap().0;
    {
        let mut d = open();
        fill(&mut d, 400);
        ok(&mut d, "CHECKPOINT");
    }
    let mut d = open();
    assert_eq!(compare(&mut d, "from pages"), (400, 238));
    // Changes over the pages: new rows above them, removals among them.
    ok(&mut d, "INSERT INTO post (uid, status, body) VALUES (3, 3, 'new')");
    ok(&mut d, "DELETE FROM post WHERE pid IN (SELECT m FROM (SELECT MAX(pid) - 1 AS m FROM post) x)");
    ok(&mut d, "DELETE FROM post WHERE pid IN (SELECT m FROM (SELECT MIN(pid) AS m FROM post) x)");
    assert_eq!(compare(&mut d, "pages and changes").0, 400);
    drop(d);
    std::fs::remove_dir_all(&dir).unwrap();
}
