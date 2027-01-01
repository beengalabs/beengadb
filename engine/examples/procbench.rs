//! What keeping plans saves a procedure's statements and a prepared one, on
//! the engine alone: no network, no log, one thread. Plans kept and plans
//! made each time are run in turn, so a busy machine slows both; the lowest
//! of the rounds is shown.
//!
//!   cargo run --release --example procbench -- [calls a round] [rounds]
use beenga_engine::sql::{bind, parse_prepared, Expr, OwnShapes, Stmt};
use beenga_engine::{Db, Value};
use std::time::Instant;

const OWNERS: i64 = 1000;
const PER: i64 = 20;

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<usize>().expect("a number"));
    let (calls, rounds) = (args.next().unwrap_or(5_000), args.next().unwrap_or(9));
    let mut d = Db::in_memory();
    for s in [
        "CREATE TABLE owner (name VARCHAR(20))",
        "CREATE TABLE item IN owner (n INT, note VARCHAR(20))",
        "CREATE PROCEDURE look(a INT) BEGIN SELECT id, n, note FROM item WHERE id = a; END",
        "CREATE PROCEDURE joined(a INT) BEGIN SELECT o.name, i.id, i.n FROM item i JOIN owner o ON o.id = i.owner_id WHERE i.owner_id = a AND i.n >= 0 ORDER BY i.id LIMIT 5; END",
        "CREATE PROCEDURE change(a INT) BEGIN UPDATE item SET n = n + 1 WHERE id = a; END",
        "CREATE PROCEDURE work(a INT) BEGIN DECLARE k INT; SELECT owner_id INTO k FROM item WHERE id = a; UPDATE item SET n = n + 1 WHERE id = a; SELECT COUNT(*), SUM(n) FROM item WHERE owner_id = k; END",
    ] {
        d.execute(s).unwrap();
    }
    for o in 1..=OWNERS {
        d.execute(&format!("INSERT INTO owner (name) VALUES ('o{o}')")).unwrap();
        let rows: Vec<String> = (0..PER).map(|i| format!("({o}, {i}, 'note')")).collect();
        d.execute(&format!("INSERT INTO item (owner_id, n, note) VALUES {}", rows.join(","))).unwrap();
    }
    let prepared: Vec<(&str, Stmt)> = ["SELECT id, n, note FROM item WHERE id = ?", "UPDATE item SET n = n + 1 WHERE id = ?"].map(|t| (t, parse_prepared(t).unwrap().0)).into();
    println!("microseconds for each, the lowest of {rounds} rounds of {calls}\n{:<44} {:>8} {:>8}", "", "kept", "planned");
    let show = |what: &str, d: &mut Db, run: &mut dyn FnMut(&mut Db, i64)| {
        let mut best = [f64::MAX; 2];
        for _ in 0..rounds {
            for (i, keeping) in [true, false].into_iter().enumerate() {
                d.set_keeping(keeping);
                let t0 = Instant::now();
                for k in 0..calls as i64 {
                    run(d, 1 + k * 7919 % (OWNERS * if what.contains("joined") { 1 } else { PER }));
                }
                best[i] = best[i].min(t0.elapsed().as_secs_f64() * 1e6 / calls as f64);
            }
        }
        println!("{what:<44} {:>8.1} {:>8.1}", best[0], best[1]);
    };
    for name in ["look", "joined", "change", "work"] {
        show(&format!("CALL {name}"), &mut d, &mut |d, k| {
            d.call_as(0, name, &[Expr::Lit(Value::Int(k))]).unwrap();
        });
    }
    for (text, stmt) in &prepared {
        let own = OwnShapes::default();
        show(text, &mut d, &mut |d, k| {
            let values = vec![Value::Int(k)];
            let full = bind(stmt, &values).unwrap();
            let kept = own.fill(&[], values, &full, None, || Some(stmt.clone()));
            d.run_kept(0, full, false, kept.as_ref()).unwrap();
        });
    }
    // The totals the changes left are the rows'.
    d.check_kept().unwrap();
}
