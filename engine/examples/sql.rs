//! Run SQL from stdin, one statement per line, on a database in memory, or
//! on a log file if one is named. Prints each result, tab-separated.
//!
//!   echo "SELECT 1 + 1" | cargo run -q --example sql [log file]
use beenga_engine::*;
use std::io::Read;

fn main() {
    let mut src = String::new();
    std::io::stdin().read_to_string(&mut src).unwrap();
    let mut db = match std::env::args().nth(1) {
        Some(p) => Db::open(std::path::Path::new(&p), Flush::System).unwrap_or_else(|e| panic!("{e}")).0,
        None => Db::in_memory(),
    };
    // With BEENGA_MARK set, a line holding only the byte 0x1E ends each result.
    let marked = std::env::var_os("BEENGA_MARK").is_some();
    for line in src.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match db.execute(line) {
            Ok(Output::Rows { rows, .. }) => {
                for r in rows {
                    println!("{}", r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\t"));
                }
            }
            Ok(Output::Done { affected, .. }) => println!("OK {affected}"),
            Err(e) => println!("ERROR {e}"),
        }
        if marked {
            println!("\u{1e}");
        }
    }
}
