//! What encryption adds to one commit, piece by piece: the log's entry and
//! the answer. No disk and no network.
//!
//!   cargo run --release --features server --example sealbench
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use beenga_engine::log::{Log, Medium, Mem};
use beenga_engine::sealed::{Keys, Sealed};
use std::hint::black_box;
use std::time::Instant;

fn each(what: &str, n: u32, mut f: impl FnMut()) {
    let mut best = f64::MAX;
    for _ in 0..5 {
        let from = Instant::now();
        (0..n).for_each(|_| f());
        best = best.min(from.elapsed().as_nanos() as f64 / n as f64);
    }
    println!("{what}: {best:.0} ns");
}

fn main() {
    let body = vec![7u8; 240];
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &[3; 32]).unwrap());
    each("12 random bytes", 100_000, || {
        let mut b = [0u8; 12];
        aws_lc_rs::rand::fill(&mut b).unwrap();
        black_box(b);
    });
    each("4,096 random bytes", 20_000, || {
        let mut b = [0u8; 4096];
        aws_lc_rs::rand::fill(&mut b).unwrap();
        black_box(b[0]);
    });
    each("sealing 280 bytes", 100_000, || {
        let mut b = vec![7u8; 280];
        key.seal_in_place_append_tag(Nonce::assume_unique_for_key([1; 12]), Aad::from([0u8; 16]), &mut b).unwrap();
        black_box(b);
    });
    let mut plain = Log::open(Mem::default()).unwrap().0;
    each("an entry of 240 bytes, plain log", 50_000, || plain.append(&body).unwrap());
    let keys = Keys::generate().unwrap();
    let mut sealed = Log::open(Sealed::create(Mem::default(), &keys.public()).unwrap()).unwrap().0;
    each("an entry of 240 bytes, sealed log", 50_000, || sealed.append(&body).unwrap());
    // As a round of commits writes them.
    let mut round = Sealed::create(Mem::default(), &keys.public()).unwrap();
    each("sealing 64 entries of one round", 1_000, || {
        round.expect(64).unwrap();
        (0..64).for_each(|_| round.append(&body).unwrap());
    });
}
