//! The layered map against a plain sorted map, with and without a base.

use beenga_engine::store::{Base, Layered};
use std::collections::BTreeMap;
use std::ops::Bound;

/// A base held in memory, for tests.
struct VecBase(Vec<(u32, String)>);

impl Base<u32, String> for VecBase {
    fn get(&self, k: &u32) -> Option<String> {
        self.0.binary_search_by(|(x, _)| x.cmp(k)).ok().map(|i| self.0[i].1.clone())
    }
    fn range<'a>(&'a self, lo: Bound<&u32>, hi: Bound<&u32>) -> Box<dyn Iterator<Item = (u32, String)> + 'a> {
        let (lo, hi) = (lo.cloned(), hi.cloned());
        Box::new(self.0.iter().filter(move |(k, _)| (lo, hi).contains(k)).cloned())
    }
    fn last_in(&self, lo: Bound<&u32>, hi: Bound<&u32>) -> Option<(u32, String)> {
        self.range(lo, hi).last()
    }
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
}

use std::ops::RangeBounds;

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

fn bound(r: &mut Rng) -> Bound<u32> {
    match r.below(3) {
        0 => Bound::Unbounded,
        1 => Bound::Included(r.below(60) as u32),
        _ => Bound::Excluded(r.below(60) as u32),
    }
}

fn same(l: &Layered<u32, String>, m: &BTreeMap<u32, String>, r: &mut Rng, at: &str) {
    assert_eq!(l.len(), m.len() as u64, "{at}: length");
    let all: Vec<(u32, String)> = l.iter().map(|(k, v)| (*k, v.into_owned())).collect();
    let want: Vec<(u32, String)> = m.iter().map(|(k, v)| (*k, v.clone())).collect();
    assert_eq!(all, want, "{at}: every entry");
    // Many at once: each that is there, once, whatever order they are asked in.
    let ask: Vec<u32> = (0..r.below(50)).map(|_| r.below(60) as u32).collect();
    let mut shown = Vec::new();
    l.each_of(&ask, &mut |i, v| shown.push((i, v.clone())));
    shown.sort();
    let there: Vec<(usize, String)> = ask.iter().enumerate().filter_map(|(i, k)| Some((i, m.get(k)?.clone()))).collect();
    assert_eq!(shown, there, "{at}: each of {ask:?}");
    let mut find = l.finder();
    for _ in 0..8 {
        let k = r.below(60) as u32;
        assert_eq!(l.get(&k).map(|v| v.into_owned()), m.get(&k).cloned(), "{at}: get {k}");
        assert_eq!(l.contains_key(&k), m.contains_key(&k), "{at}: contains {k}");
        let (lo, hi) = (bound(r), bound(r));
        let bad = match (&lo, &hi) {
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => a > b || (a == b && (matches!(lo, Bound::Excluded(_)) && matches!(hi, Bound::Excluded(_)))),
            _ => false,
        };
        if bad {
            continue; // BTreeMap panics on these
        }
        let got: Vec<u32> = l.range((lo, hi)).map(|(k, _)| *k).collect();
        let want: Vec<u32> = m.range((lo, hi)).map(|(k, _)| *k).collect();
        assert_eq!(got, want, "{at}: range {lo:?}..{hi:?}");
        // Shown in place: the same entries in the same order, and it stops when told to.
        let want: Vec<(u32, String)> = m.range((lo, hi)).map(|(k, v)| (*k, v.clone())).collect();
        let mut shown = Vec::new();
        assert!(l.for_each_in((lo, hi), &mut |k, v| {
            shown.push((*k, v.clone()));
            true
        }));
        assert_eq!(shown, want, "{at}: shown in {lo:?}..{hi:?}");
        let (stop_after, mut n) = (r.below(4) as usize, 0);
        let ended = l.for_each_in((lo, hi), &mut |_, _| {
            n += 1;
            n <= stop_after
        });
        assert_eq!((ended, n), (want.len() <= stop_after, want.len().min(stop_after + 1)), "{at}: stopping after {stop_after} in {lo:?}..{hi:?}");
        // With a function that makes the value given: a whole copy here, so the same.
        let whole = |v: &String| v.clone();
        let got: Vec<(u32, String)> = l.range_with((lo, hi), &whole).map(|(k, v)| (*k, v.into_owned())).collect();
        assert_eq!(got, want, "{at}: range_with {lo:?}..{hi:?}");
        for (find, how) in [(&mut l.finder(), "alone"), (&mut find, "after others")] {
            let mut seen = None;
            assert_eq!(find(&k, &mut |v| seen = Some(v.clone())), m.contains_key(&k), "{at}: find {k} {how}");
            assert_eq!(seen, m.get(&k).cloned(), "{at}: find {k} {how}");
        }
        assert_eq!(l.get_with(&k, &whole).map(|v| v.into_owned()), m.get(&k).cloned(), "{at}: get_with {k}");
        let got = l.last_in((lo, hi)).map(|(k, v)| (*k, v.into_owned()));
        let want = m.range((lo, hi)).next_back().map(|(k, v)| (*k, v.clone()));
        assert_eq!(got, want, "{at}: last in {lo:?}..{hi:?}");
        let _ = (lo, hi).contains(&0);
    }
}

#[test]
fn a_layered_map_answers_as_a_sorted_map_does() {
    let mut r = Rng(0x9e3779b97f4a7c15);
    let mut cases = 0;
    for round in 0..300 {
        let mut m: BTreeMap<u32, String> = BTreeMap::new();
        // Start from a base about half the time, some of them empty.
        let mut l: Layered<u32, String> = Layered::new();
        if round % 2 == 1 {
            let n = r.below(40);
            for _ in 0..n {
                let k = r.below(60) as u32;
                m.insert(k, format!("b{k}"));
            }
            l.set_base(Box::new(VecBase(m.iter().map(|(k, v)| (*k, v.clone())).collect())));
        }
        same(&l, &m, &mut r, &format!("round {round} start"));
        for step in 0..60 {
            let k = r.below(60) as u32;
            match r.below(4) {
                0 | 1 => {
                    let v = format!("v{step}");
                    let got = if r.below(2) == 0 { l.insert(k, v.clone()) } else { l.put(&k, v.clone()) };
                    assert_eq!(got, m.insert(k, v), "insert {k}");
                }
                2 => assert_eq!(l.remove(&k), m.remove(&k), "remove {k}"),
                _ => {
                    let got = l.update(&k, || "new".into(), |v| {
                        v.push('+');
                        v.clone()
                    });
                    let e = m.entry(k).or_insert_with(|| "new".into());
                    e.push('+');
                    assert_eq!(&got, e, "update {k}");
                }
            }
            same(&l, &m, &mut r, &format!("round {round} step {step}"));
            cases += 1;
        }
        // A copy reads the same.
        same(&l.clone(), &m, &mut r, &format!("round {round} copy"));
    }
    assert_eq!(cases, 18_000);
}

#[test]
fn removals_over_a_base_hide_what_is_below() {
    let mut l: Layered<u32, String> = Layered::new();
    l.set_base(Box::new(VecBase(vec![(1, "a".into()), (2, "b".into()), (3, "c".into())])));
    assert_eq!(l.remove(&3), Some("c".into()));
    assert_eq!(l.remove(&3), None, "a second removal finds nothing");
    assert_eq!(l.len(), 2);
    assert_eq!(l.last_in(..).map(|(k, _)| *k), Some(2), "the last entry skips the removed one");
    l.remove(&2);
    l.remove(&1);
    assert_eq!(l.last_in(..), None);
    assert!(l.is_empty());
    assert_eq!(l.changed(), 3, "each removal is kept as a change");
}

/// A run read back from a real page file, used directly as a base: every
/// read it offers, with every kind of bound, against a sorted map. Bounds
/// fall on stored keys, between them and past both ends; some values are
/// bigger than a page, and the cache holds about three blocks.
#[test]
fn a_page_run_answers_as_a_sorted_map_does() {
    use beenga_engine::pages::{Keys, Opened, PageWriter, PAGE};
    let dir = std::env::temp_dir().join(format!("beenga-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut r = Rng(0x5eed_0006);
    for (round, n) in [0u32, 1, 2, 40, 3000].into_iter().enumerate() {
        let mut m = BTreeMap::new();
        let mut k = 10u32;
        for _ in 0..n {
            k += 1 + r.below(3) as u32 * 2; // gaps, so some bounds fall between keys
            let len = match r.below(50) {
                0 => PAGE + r.below(PAGE as u64 * 2) as usize, // spans pages
                _ => r.below(300) as usize,
            };
            m.insert(k, format!("{k}:").repeat(len / 6 + 1));
        }
        let mut l: Layered<u32, String> = Layered::new();
        for (k, v) in &m {
            l.insert(*k, v.clone());
        }
        let path = dir.join(format!("p{round}"));
        let mut w = PageWriter::create(&path, &Keys::plain()).unwrap();
        w.run("t", &l).unwrap();
        w.finish(b"").unwrap();
        let mut o = Opened::open(&path, &Keys::plain(), 3 * PAGE, u64::MAX).unwrap();
        let run = o.take::<u32, String>("t").unwrap();
        let base: &dyn Base<u32, String> = &run;
        let at = format!("{n} entries");
        assert_eq!(base.len(), m.len() as u64, "{at}: length");
        let all: Vec<(u32, String)> = base.range(Bound::Unbounded, Bound::Unbounded).collect();
        assert_eq!(all, m.clone().into_iter().collect::<Vec<_>>(), "{at}: every entry");
        // Shown in place, and given cut down by a function: the same entries.
        let cut = |v: &String| v[..v.len().min(3)].to_string();
        for _ in 0..20 {
            let (lo, hi) = (bound(&mut r), bound(&mut r));
            let (lo, hi) = (lo.map(|k| k * 100), hi.map(|k| k * 100));
            let want: Vec<(u32, String)> = base.range(lo.as_ref(), hi.as_ref()).collect();
            let mut shown = Vec::new();
            assert!(base.for_each_in(lo.as_ref(), hi.as_ref(), &mut |k, v| {
                shown.push((*k, v.clone()));
                true
            }));
            assert_eq!(shown, want, "{at}: shown in {lo:?}..{hi:?}");
            let got: Vec<(u32, String)> = base.range_with(lo.as_ref(), hi.as_ref(), &cut).collect();
            assert_eq!(got, want.iter().map(|(k, v)| (*k, cut(v))).collect::<Vec<_>>(), "{at}: cut in {lo:?}..{hi:?}");
            let mut n = 0;
            let ended = base.for_each_in(lo.as_ref(), hi.as_ref(), &mut |_, _| {
                n += 1;
                n < 3
            });
            assert_eq!((ended, n), (want.len() < 3, want.len().min(3)), "{at}: stopping in {lo:?}..{hi:?}");
        }
        for (k, v) in all.iter().take(50) {
            assert_eq!(base.get_with(k, &cut), Some(cut(v)));
            assert_eq!(base.get_with(&(k + 1), &cut), m.get(&(k + 1)).map(&cut));
        }
        // The cache counts a block by what it takes once read: at least each
        // entry's own size and its string's bytes. Read whole into a cache
        // big enough to keep every block.
        let mut big = Opened::open(&path, &Keys::plain(), 1 << 30, u64::MAX).unwrap();
        let whole = big.take::<u32, String>("t").unwrap();
        let _ = (&whole as &dyn Base<u32, String>).range(Bound::Unbounded, Bound::Unbounded).count();
        let least: usize = m.values().map(|v| std::mem::size_of::<(u32, String)>() + v.len()).sum();
        let held = whole.file().cache_use().bytes;
        assert!(held >= least, "{at}: the cache counts {held} bytes for rows that take at least {least}");
        let keys: Vec<u32> = m.keys().copied().collect();
        let pick = |r: &mut Rng| -> u32 {
            match (r.below(3), keys.is_empty()) {
                (0, false) => keys[r.below(keys.len() as u64) as usize],
                (1, false) => keys[r.below(keys.len() as u64) as usize] + 1,
                _ => r.below(k as u64 + 20) as u32,
            }
        };
        let bound_of = |r: &mut Rng, x: u32| match r.below(3) {
            0 => Bound::Unbounded,
            1 => Bound::Included(x),
            _ => Bound::Excluded(x),
        };
        for _ in 0..1000 {
            let x = pick(&mut r);
            assert_eq!(base.get(&x), m.get(&x).cloned(), "{at}: get {x}");
            let (a, b) = (pick(&mut r), pick(&mut r));
            let (a, b) = (a.min(b), a.max(b));
            let lo = bound_of(&mut r, a);
            let hi = bound_of(&mut r, b);
            if a == b && matches!((lo, hi), (Bound::Excluded(_), Bound::Excluded(_))) {
                continue; // a BTreeMap refuses this range
            }
            let want: Vec<(u32, String)> = m.range((lo, hi)).map(|(k, v)| (*k, v.clone())).collect();
            let got: Vec<(u32, String)> = base.range(lo.as_ref(), hi.as_ref()).collect();
            assert_eq!(got, want, "{at}: range {lo:?}..{hi:?}");
            assert_eq!(base.last_in(lo.as_ref(), hi.as_ref()), want.last().cloned(), "{at}: last in {lo:?}..{hi:?}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding the last entry past many that were taken out asks the base again
/// only where one of them was the base's own last: each time costs a read of
/// a page.
#[test]
fn the_base_is_asked_only_where_its_last_was_taken_out() {
    struct Counted(BTreeMap<u32, String>, std::sync::Arc<std::sync::atomic::AtomicU64>);
    impl Base<u32, String> for Counted {
        fn get(&self, k: &u32) -> Option<String> {
            self.0.get(k).cloned()
        }
        fn range<'a>(&'a self, lo: Bound<&u32>, hi: Bound<&u32>) -> Box<dyn Iterator<Item = (u32, String)> + 'a> {
            Box::new(self.0.range((lo.cloned(), hi.cloned())).map(|(k, v)| (*k, v.clone())))
        }
        fn last_in(&self, lo: Bound<&u32>, hi: Bound<&u32>) -> Option<(u32, String)> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.range((lo.cloned(), hi.cloned())).next_back().map(|(k, v)| (*k, v.clone()))
        }
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
    }
    let count = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut l: Layered<u32, String> = Layered::default();
    l.set_base(Box::new(Counted((1..=10).map(|k| (k, k.to_string())).collect(), count.clone())));
    // Put in and taken out again, past all the base has.
    for k in 11..=1000 {
        l.insert(k, "x".into());
    }
    for k in 11..=1000 {
        l.remove(&k);
    }
    assert_eq!(l.last_in(..).map(|(k, _)| *k), Some(10));
    let asked = || count.swap(0, std::sync::atomic::Ordering::SeqCst);
    assert!(asked() <= 2, "it was asked at each");
    l.remove(&10);
    l.remove(&9);
    assert_eq!(l.last_in(..).map(|(k, _)| *k), Some(8), "one taken out was found");
    assert!(asked() <= 4);
}
