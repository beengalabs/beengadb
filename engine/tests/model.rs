//! Random work against a plain model of the same rules, with transactions,
//! rollbacks and restarts. After every step the engine must show exactly
//! what the model shows, and refuse exactly what the model refuses.

use beenga_engine::log::Mem;
use beenga_engine::*;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Mem>>);
impl Medium for Shared {
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        self.0.lock().unwrap().read_all()
    }
    fn append(&mut self, b: &[u8]) -> io::Result<()> {
        self.0.lock().unwrap().append(b)
    }
    fn truncate(&mut self, n: u64) -> io::Result<()> {
        self.0.lock().unwrap().truncate(n)
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The model: plain maps, no ordering tricks.
#[derive(Clone, Default, PartialEq, Debug)]
struct Model {
    customer: BTreeMap<u64, (String, i64)>,
    product: BTreeMap<u64, String>,
    orders: BTreeMap<u64, (u64, Option<String>)>,
    line: BTreeMap<u64, (u64, u64, i64)>, // order, product, qty
    next: [u64; 4],
}

impl Model {
    fn rows(&self) -> [Vec<String>; 4] {
        [
            self.customer.iter().map(|(id, (n, c))| format!("{id}|{n}|{c}")).collect(),
            self.product.iter().map(|(id, t)| format!("{id}|{t}")).collect(),
            self.orders.iter().map(|(id, (c, note))| format!("{id}|{c}|{}", note.clone().unwrap_or("NULL".into()))).collect(),
            self.line.iter().map(|(id, (o, p, q))| format!("{id}|{}|{o}|{p}|{q}", self.orders[o].0)).collect(),
        ]
    }
}

fn engine_rows(db: &mut Db) -> [Vec<String>; 4] {
    let mut q = |s: &str| -> Vec<String> {
        db.execute(s).unwrap().rows().iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
    };
    [
        q("SELECT * FROM customer ORDER BY id"),
        q("SELECT * FROM product ORDER BY id"),
        q("SELECT * FROM orders ORDER BY id"),
        q("SELECT * FROM line ORDER BY id"),
    ]
}

fn run(seed: u64, steps: usize) -> (usize, usize, usize) {
    let mut rng = Rng(seed);
    let medium = Shared::default();
    let (mut db, _) = Db::open_on(Box::new(medium.clone())).unwrap();
    db.execute_all(
        "CREATE TABLE customer (name TEXT NOT NULL, credit INT NOT NULL DEFAULT 0);
         CREATE TABLE product (title TEXT NOT NULL);
         CREATE TABLE orders IN customer (note TEXT);
         CREATE TABLE line IN orders ALSO product (qty INT NOT NULL);",
    )
    .unwrap();
    let mut m = Model { next: [1; 4], ..Default::default() };
    let mut saved: Option<Model> = None; // the model at BEGIN
    let (mut refusals, mut restarts, mut rollbacks) = (0, 0, 0);

    for step in 0..steps {
        let pick = rng.below(100);
        let id = |rng: &mut Rng, n: u64| 1 + rng.below(n.max(1) + 2);
        let (sql, expect_ok): (String, bool) = match pick {
            0..=14 => {
                let credit = rng.below(2000) as i64 - 1000;
                let s = format!("INSERT INTO customer (name, credit) VALUES ('c{step}', {credit})");
                m.customer.insert(m.next[0], (format!("c{step}"), credit));
                m.next[0] += 1;
                (s, true)
            }
            15..=21 => {
                let s = format!("INSERT INTO product (title) VALUES ('p{step}')");
                m.product.insert(m.next[1], format!("p{step}"));
                m.next[1] += 1;
                (s, true)
            }
            22..=37 => {
                let c = id(&mut rng, m.next[0]);
                let note = if rng.below(3) == 0 { "NULL".to_string() } else { format!("'n{step}'") };
                let ok = m.customer.contains_key(&c);
                if ok {
                    m.orders.insert(m.next[2], (c, if note == "NULL" { None } else { Some(format!("n{step}")) }));
                    m.next[2] += 1;
                }
                (format!("INSERT INTO orders (customer_id, note) VALUES ({c}, {note})"), ok)
            }
            38..=55 => {
                let (o, p, q) = (id(&mut rng, m.next[2]), id(&mut rng, m.next[1]), rng.below(100) as i64);
                let ok = m.orders.contains_key(&o) && m.product.contains_key(&p);
                if ok {
                    m.line.insert(m.next[3], (o, p, q));
                    m.next[3] += 1;
                }
                (format!("INSERT INTO line (orders_id, product_id, qty) VALUES ({o}, {p}, {q})"), ok)
            }
            56..=62 => {
                // Add to every line of one order; refused as a whole if any would overflow.
                let (o, k) = (id(&mut rng, m.next[2]), rng.below(1 << 31) as i64);
                let ok = m.line.values().filter(|l| l.0 == o).all(|l| l.2 + k <= i32::MAX as i64);
                if ok {
                    for l in m.line.values_mut().filter(|l| l.0 == o) {
                        l.2 += k;
                    }
                }
                (format!("UPDATE line SET qty = qty + {k} WHERE orders_id = {o}"), ok)
            }
            63..=69 => {
                let (o, c) = (id(&mut rng, m.next[2]), id(&mut rng, m.next[0]));
                let ok = !m.orders.contains_key(&o) || m.customer.contains_key(&c);
                if ok {
                    if let Some(x) = m.orders.get_mut(&o) {
                        x.0 = c;
                    }
                }
                (format!("UPDATE orders SET customer_id = {c} WHERE id = {o}"), ok)
            }
            70..=74 => {
                let c = id(&mut rng, m.next[0]);
                m.customer.remove(&c);
                let gone: Vec<u64> = m.orders.iter().filter(|(_, x)| x.0 == c).map(|(k, _)| *k).collect();
                for o in &gone {
                    m.orders.remove(o);
                }
                m.line.retain(|_, l| !gone.contains(&l.0));
                (format!("DELETE FROM customer WHERE id = {c}"), true)
            }
            75..=78 => {
                let o = id(&mut rng, m.next[2]);
                m.orders.remove(&o);
                m.line.retain(|_, l| l.0 != o);
                (format!("DELETE FROM orders WHERE id = {o}"), true)
            }
            79..=82 => {
                let p = id(&mut rng, m.next[1]);
                let ok = !m.line.values().any(|l| l.1 == p);
                if ok {
                    m.product.remove(&p);
                }
                (format!("DELETE FROM product WHERE id = {p}"), ok)
            }
            83..=85 => {
                let l = id(&mut rng, m.next[3]);
                m.line.remove(&l);
                (format!("DELETE FROM line WHERE id = {l}"), true)
            }
            86..=89 => {
                if saved.is_some() {
                    ("COMMIT".into(), true)
                } else {
                    saved = Some(m.clone());
                    ("BEGIN".into(), true)
                }
            }
            90..=93 => {
                if let Some(s) = saved.take() {
                    m = s;
                    rollbacks += 1;
                }
                ("ROLLBACK".into(), true)
            }
            94..=96 => {
                // A failed statement: changes nothing anywhere.
                (format!("INSERT INTO customer (name, credit) VALUES ('ok{step}', 1), (NULL, 2)"), false)
            }
            _ => {
                // Restart. Work not committed is gone.
                drop(db);
                db = Db::open_on(Box::new(medium.clone())).unwrap().0;
                if let Some(s) = saved.take() {
                    m = s;
                }
                restarts += 1;
                assert_eq!(engine_rows(&mut db), m.rows(), "seed {seed} step {step}: after restart");
                continue;
            }
        };
        if sql == "COMMIT" {
            saved = None;
        }
        let before = if expect_ok { None } else { Some(engine_rows(&mut db)) };
        let got = db.execute(&sql);
        assert_eq!(got.is_ok(), expect_ok, "seed {seed} step {step}: {sql} -> {got:?}");
        if !expect_ok {
            refusals += 1;
            assert_eq!(Some(engine_rows(&mut db)), before, "seed {seed} step {step}: a refused statement changed something");
        }
        assert_eq!(engine_rows(&mut db), m.rows(), "seed {seed} step {step}: {sql}");
        // The owner's fast path agrees with the model too.
        if step % 10 == 0 {
            let o = 1 + rng.below(m.next[2]);
            let want: Vec<String> = m.line.iter().filter(|(_, l)| l.0 == o).map(|(id, l)| format!("{id}|{}|{}", l.1, l.2)).collect();
            let got: Vec<String> = db
                .execute(&format!("SELECT id, product_id, qty FROM line WHERE orders_id = {o} ORDER BY id"))
                .unwrap()
                .rows()
                .iter()
                .map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|"))
                .collect();
            assert_eq!(got, want, "seed {seed} step {step}: lines of order {o}");
            let c = 1 + rng.below(m.next[0]);
            let want: Vec<String> = m.orders.iter().filter(|(_, x)| x.0 == c).map(|(id, _)| id.to_string()).collect();
            let got: Vec<String> =
                db.execute(&format!("SELECT id FROM orders WHERE customer_id = {c} ORDER BY id")).unwrap().rows().iter().map(|r| r[0].to_string()).collect();
            assert_eq!(got, want, "seed {seed} step {step}: orders of customer {c}");
        }
    }
    (refusals, restarts, rollbacks)
}

#[test]
fn random_work_matches_the_model() {
    let mut totals = (0, 0, 0);
    for seed in 1..=12u64 {
        let (a, b, c) = run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 1500);
        totals = (totals.0 + a, totals.1 + b, totals.2 + c);
    }
    eprintln!("refused {} statements, {} restarts, {} rollbacks", totals.0, totals.1, totals.2);
    assert!(totals.0 > 500 && totals.1 > 200 && totals.2 > 100, "{totals:?}");
}
