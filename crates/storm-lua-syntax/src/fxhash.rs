//! Fast, deterministic, zero-dependency FxHash hasher for internal maps and sets.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

const K: u64 = 0x517c_c1b7_2722_0a95;

#[derive(Default, Clone)]
pub(crate) struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add_to_hash(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in chunks.by_ref() {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(chunk);
            self.add_to_hash(u64::from_ne_bytes(buf));
        }
        let mut rem = chunks.remainder();
        if rem.len() >= 4 {
            let mut buf = [0u8; 4];
            buf.copy_from_slice(&rem[..4]);
            self.add_to_hash(u32::from_ne_bytes(buf) as u64);
            rem = &rem[4..];
        }
        if rem.len() >= 2 {
            let mut buf = [0u8; 2];
            buf.copy_from_slice(&rem[..2]);
            self.add_to_hash(u16::from_ne_bytes(buf) as u64);
            rem = &rem[2..];
        }
        if let Some(&last) = rem.first() {
            self.add_to_hash(last as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub(crate) type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
#[allow(dead_code)]
pub(crate) type FxHashSet<K> = HashSet<K, FxBuildHasher>;
