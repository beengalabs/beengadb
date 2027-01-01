//! Lists that are nearly always short, held in place: no allocation, and no
//! pointer to follow to compare two of them. A row's key is one, and what a
//! statement touches is in a few more.

use std::hash::{BuildHasher, Hash, Hasher};

/// A list with room for `N` in place. A longer one is on the heap.
#[derive(Clone)]
pub struct Short<T, const N: usize>(Held<T, N>);

#[derive(Clone)]
enum Held<T, const N: usize> {
    Here(u8, [T; N]),
    Heap(Vec<T>),
}

impl<T: Copy + Default, const N: usize> Short<T, N> {
    pub fn new() -> Self {
        const { assert!(N < 256) };
        Short(Held::Here(0, [T::default(); N]))
    }

    pub fn push(&mut self, x: T) {
        match &mut self.0 {
            Held::Here(n, a) if (*n as usize) < N => {
                a[*n as usize] = x;
                *n += 1;
            }
            Held::Here(_, a) => {
                let mut v = Vec::with_capacity(N * 2);
                v.extend_from_slice(a);
                v.push(x);
                self.0 = Held::Heap(v);
            }
            Held::Heap(v) => v.push(x),
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        match &mut self.0 {
            Held::Here(0, _) => None,
            Held::Here(n, a) => {
                *n -= 1;
                Some(a[*n as usize])
            }
            Held::Heap(v) => v.pop(),
        }
    }

    pub fn truncate(&mut self, len: usize) {
        match &mut self.0 {
            Held::Here(n, _) => *n = (*n).min(len.min(N) as u8),
            Held::Heap(v) => v.truncate(len),
        }
    }

    pub fn clear(&mut self) {
        self.truncate(0);
    }

    pub fn extend_from_slice(&mut self, l: &[T]) {
        l.iter().for_each(|x| self.push(*x));
    }

    /// Bytes on the heap.
    pub fn heap_bytes(&self) -> usize {
        match &self.0 {
            Held::Here(..) => 0,
            Held::Heap(v) => v.capacity() * std::mem::size_of::<T>(),
        }
    }
}

impl<T: Copy + Default, const N: usize> Default for Short<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> std::ops::Deref for Short<T, N> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        match &self.0 {
            Held::Here(n, a) => &a[..*n as usize],
            Held::Heap(v) => v,
        }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Short<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        match &mut self.0 {
            Held::Here(n, a) => &mut a[..*n as usize],
            Held::Heap(v) => v,
        }
    }
}

// Compared, ordered and hashed as the list it holds, wherever it holds it.
impl<T: PartialEq, const N: usize> PartialEq for Short<T, N> {
    #[inline]
    fn eq(&self, o: &Self) -> bool {
        **self == **o
    }
}
impl<T: Eq, const N: usize> Eq for Short<T, N> {}
impl<T: Ord, const N: usize> PartialOrd for Short<T, N> {
    #[inline]
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<T: Ord, const N: usize> Ord for Short<T, N> {
    #[inline]
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (**self).cmp(&**o)
    }
}
impl<T: Hash, const N: usize> Hash for Short<T, N> {
    fn hash<H: Hasher>(&self, h: &mut H) {
        (**self).hash(h)
    }
}
impl<T, const N: usize> std::borrow::Borrow<[T]> for Short<T, N> {
    fn borrow(&self) -> &[T] {
        self
    }
}
impl<T: std::fmt::Debug, const N: usize> std::fmt::Debug for Short<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

impl<T: Copy + Default, const N: usize> Extend<T> for Short<T, N> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, it: I) {
        it.into_iter().for_each(|x| self.push(x));
    }
}
impl<T: Copy + Default, const N: usize> FromIterator<T> for Short<T, N> {
    fn from_iter<I: IntoIterator<Item = T>>(it: I) -> Self {
        let mut s = Self::new();
        s.extend(it);
        s
    }
}
impl<T: Copy + Default, const N: usize> From<&[T]> for Short<T, N> {
    fn from(l: &[T]) -> Self {
        l.iter().copied().collect()
    }
}
impl<T: Copy + Default, const N: usize, const M: usize> From<[T; M]> for Short<T, N> {
    fn from(l: [T; M]) -> Self {
        l.into_iter().collect()
    }
}
impl<T: Copy + Default, const N: usize> From<Vec<T>> for Short<T, N> {
    fn from(l: Vec<T>) -> Self {
        l.into_iter().collect()
    }
}
impl<'a, T, const N: usize> IntoIterator for &'a Short<T, N> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// How many a `Few` looks through one by one before it keeps a hashed set.
const LOOK: usize = 16;

/// A set that is nearly always small: looked through while it is, hashed once
/// it isn't. Two of them are equal if they hold the same.
#[derive(Clone)]
pub struct Few<T, const N: usize> {
    list: Short<T, N>,
    /// The same again, once there are more than `LOOK`.
    more: Option<Box<std::collections::HashSet<T, Quick>>>,
}

impl<T: Copy + Default + Eq + Hash, const N: usize> Few<T, N> {
    pub fn contains(&self, x: &T) -> bool {
        match &self.more {
            None => self.list.contains(x),
            Some(m) => m.contains(x),
        }
    }

    pub fn insert(&mut self, x: T) -> bool {
        if self.contains(&x) {
            return false;
        }
        self.list.push(x);
        match &mut self.more {
            Some(m) => {
                m.insert(x);
            }
            None if self.list.len() > LOOK => self.more = Some(Box::new(self.list.iter().copied().collect())),
            None => {}
        }
        true
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.list.iter()
    }

    /// Whether the two have something in common.
    pub fn meets(&self, o: &Self) -> bool {
        let (s, l) = if self.len() <= o.len() { (self, o) } else { (o, self) };
        s.iter().any(|x| l.contains(x))
    }
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few { list: Short::new(), more: None }
    }
}
impl<T: Copy + Default + Eq + Hash, const N: usize> PartialEq for Few<T, N> {
    fn eq(&self, o: &Self) -> bool {
        self.len() == o.len() && self.iter().all(|x| o.contains(x))
    }
}
impl<T: std::fmt::Debug, const N: usize> std::fmt::Debug for Few<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.list.iter()).finish()
    }
}
impl<T: Copy + Default + Eq + Hash, const N: usize> Extend<T> for Few<T, N> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, it: I) {
        it.into_iter().for_each(|x| {
            self.insert(x);
        });
    }
}
impl<T: Copy + Default + Eq + Hash, const N: usize> FromIterator<T> for Few<T, N> {
    fn from_iter<I: IntoIterator<Item = T>>(it: I) -> Self {
        let mut s = Self::default();
        s.extend(it);
        s
    }
}
impl<T: Copy + Default, const N: usize> IntoIterator for Few<T, N> {
    type Item = T;
    type IntoIter = ShortIter<T, N>;
    fn into_iter(self) -> Self::IntoIter {
        ShortIter(self.list, 0)
    }
}
impl<'a, T, const N: usize> IntoIterator for &'a Few<T, N> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

pub struct ShortIter<T, const N: usize>(Short<T, N>, usize);
impl<T: Copy, const N: usize> Iterator for ShortIter<T, N> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        let x = self.0.get(self.1).copied();
        self.1 += 1;
        x
    }
}

/// A quick hash for numbers. It starts from a number drawn when the program
/// starts, so ids that all fall in one place can't be picked from outside.
#[derive(Clone, Copy)]
pub struct Quick(u64);

impl Default for Quick {
    fn default() -> Self {
        static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        Quick(*SEED.get_or_init(|| std::collections::hash_map::RandomState::new().hash_one(0x6265_656e_6761u64)))
    }
}

impl BuildHasher for Quick {
    type Hasher = QuickHash;
    fn build_hasher(&self) -> QuickHash {
        QuickHash(self.0)
    }
}

pub struct QuickHash(u64);

impl QuickHash {
    /// Multiply, and put the two halves of the product together: every bit of
    /// `x` reaches both ends.
    #[inline]
    fn mix(&mut self, x: u64) {
        let p = (self.0 ^ x) as u128 * 0x9E37_79B9_7F4A_7C15u128;
        self.0 = p as u64 ^ (p >> 64) as u64;
    }
}

impl Hasher for QuickHash {
    fn finish(&self) -> u64 {
        let p = self.0 as u128 * 0xD6E8_FEB8_6659_FD93u128;
        p as u64 ^ (p >> 64) as u64
    }
    fn write(&mut self, b: &[u8]) {
        for c in b.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            self.mix(u64::from_le_bytes(w));
        }
        self.mix(b.len() as u64);
    }
    fn write_u32(&mut self, x: u32) {
        self.mix(x as u64);
    }
    fn write_u64(&mut self, x: u64) {
        self.mix(x);
    }
    fn write_usize(&mut self, x: usize) {
        self.mix(x as u64);
    }
}

/// A map keyed by numbers.
pub type NumMap<K, V> = std::collections::HashMap<K, V, Quick>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashSet};

    fn hash(x: &impl Hash) -> u64 {
        Quick(7).hash_one(x)
    }

    /// Whatever is done to it, a `Short` holds what a `Vec` would, and is
    /// equal, ordered and hashed as one, in place or on the heap.
    #[test]
    fn a_short_list_is_a_list() {
        let mut x = 88172645463325252u64;
        let mut pick = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut all: Vec<(Short<(u32, u64), 3>, Vec<(u32, u64)>)> = Vec::new();
        for _ in 0..400 {
            let (mut s, mut v) = (Short::<(u32, u64), 3>::new(), Vec::new());
            for _ in 0..pick(14) {
                let e = (pick(3) as u32, pick(3));
                match pick(8) {
                    0 => assert_eq!(s.pop(), v.pop()),
                    1 => {
                        let n = pick(6) as usize;
                        s.truncate(n);
                        v.truncate(n);
                    }
                    2 => {
                        s.extend_from_slice(&[e, e]);
                        v.extend([e, e]);
                    }
                    3 if !v.is_empty() => {
                        *s.last_mut().unwrap() = e;
                        *v.last_mut().unwrap() = e;
                    }
                    4 if pick(4) == 0 => {
                        s.clear();
                        v.clear();
                    }
                    _ => {
                        s.push(e);
                        v.push(e);
                    }
                }
                assert_eq!(&*s, &v[..]);
            }
            assert_eq!(&*Short::<_, 3>::from(v.clone()), &v[..]);
            assert_eq!(&*Short::<_, 3>::from(&v[..]), &v[..]);
            all.push((s, v));
        }
        // Cut short after it was long: on the heap with fewer than fit in place.
        assert!(all.iter().any(|(s, v)| v.len() <= 3 && s.heap_bytes() > 0) && all.iter().any(|(s, _)| s.heap_bytes() == 0));
        for (a, va) in &all {
            for (b, vb) in &all {
                assert_eq!((a == b, a.cmp(b)), (va == vb, va.cmp(vb)));
                assert!(a != b || hash(a) == hash(b));
            }
            // Looked up by a slice in a map keyed by it.
            assert_eq!(hash(a), hash(&&va[..]));
        }
    }

    /// A `Few` holds what a set would, before and after it is hashed.
    #[test]
    fn a_small_set_is_a_set() {
        for n in [0u64, 1, 3, 4, 5, LOOK as u64 - 1, LOOK as u64, LOOK as u64 + 1, 40, 500] {
            let (mut f, mut s) = (Few::<(u32, u64), 4>::default(), HashSet::new());
            for i in 0..n {
                for e in [(i as u32 % 3, i / 2), (1, i)] {
                    assert_eq!(f.insert(e), s.insert(e), "{n} {e:?}");
                }
            }
            assert_eq!((f.len(), f.is_empty()), (s.len(), s.is_empty()));
            for i in 0..n + 3 {
                for t in 0..4 {
                    assert_eq!(f.contains(&(t, i)), s.contains(&(t, i)));
                }
            }
            assert_eq!(f.iter().copied().collect::<BTreeSet<_>>(), s.iter().copied().collect());
            // The same things in another order are the same set; one more or one other isn't.
            let back: Few<(u32, u64), 4> = f.iter().rev().copied().collect();
            assert_eq!(f, back);
            let mut more = back.clone();
            more.insert((9, 9));
            assert_ne!(f, more);
            // What two have in common, from either side.
            let far: Few<(u32, u64), 4> = (0..60).map(|i| (7, i)).collect();
            assert!(!f.meets(&far) && !far.meets(&f));
            let mut near = far.clone();
            near.extend(f.iter().last().copied());
            assert_eq!((f.meets(&near), near.meets(&f)), (n > 0, n > 0));
            assert_eq!(f.clone().into_iter().collect::<BTreeSet<_>>(), s.into_iter().collect());
        }
    }

    /// Ids in a row, ids far apart, and pairs spread over the places a map
    /// has (the low bits) and the marks it tells entries by (the top seven).
    #[test]
    fn the_quick_hash_spreads_ids() {
        for step in [1u64, 2, 1024, 1 << 32, (1 << 40) + 1] {
            for pair in [false, true] {
                let (mut low, mut top) = (vec![0u32; 1024], vec![0u32; 128]);
                for i in 0..64 * 1024u64 {
                    let h = if pair { hash(&(3u32, i * step)) } else { hash(&(i * step)) };
                    low[h as usize & 1023] += 1;
                    top[(h >> 57) as usize] += 1;
                }
                // 64 and 512 to each place on average.
                assert!(low.iter().all(|n| (16..=160).contains(n)), "{step} {pair}: {:?}", (low.iter().min(), low.iter().max()));
                assert!(top.iter().all(|n| (256..=1024).contains(n)), "{step} {pair}: {:?}", (top.iter().min(), top.iter().max()));
            }
        }
    }
}
