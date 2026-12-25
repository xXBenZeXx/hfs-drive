//! Keeps what was used lately in memory.

use std::collections::HashMap;
use std::hash::Hash;

/// Remembers what was used lately. As soon as the younger half is full, the older one is dropped.
pub(crate) struct Recent<V, K = u64> {
    young: HashMap<K, (V, usize)>,
    old: HashMap<K, (V, usize)>,
    /// Weight of the younger half, and what it may weigh.
    weight: usize,
    limit: usize,
}

impl<V: Clone, K: Copy + Eq + Hash> Recent<V, K> {
    pub fn new(limit: usize) -> Self {
        Recent { young: HashMap::new(), old: HashMap::new(), weight: 0, limit }
    }
    pub fn get(&mut self, key: K) -> Option<V> {
        if let Some((v, _)) = self.young.get(&key) {
            return Some(v.clone());
        }
        let (v, weight) = self.old.remove(&key)?;
        self.put(key, v.clone(), weight);
        Some(v)
    }
    /// Forgets something that is not true any more.
    pub fn remove(&mut self, key: K) {
        if let Some((_, weight)) = self.young.remove(&key) {
            self.weight -= weight;
        }
        self.old.remove(&key);
    }
    pub fn put(&mut self, key: K, value: V, weight: usize) {
        if self.weight + weight > self.limit {
            self.old = std::mem::take(&mut self.young);
            self.weight = 0;
        }
        self.weight += weight;
        if let Some((_, before)) = self.young.insert(key, (value, weight)) {
            self.weight -= before;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_things_are_forgotten() {
        let mut r = Recent::new(3);
        for i in 0..3 {
            r.put(i, i * 10, 1);
        }
        r.put(3, 30, 1);
        // All of them are still there, and 0 moves to the younger half.
        assert_eq!(r.get(0), Some(0));
        r.put(4, 40, 1);
        r.put(5, 50, 1);
        assert_eq!((r.get(0), r.get(1), r.get(5)), (Some(0), None, Some(50)));
        r.put(5, 55, 1);
        assert_eq!(r.get(5), Some(55));
        r.remove(5);
        r.remove(4);
        assert_eq!((r.get(4), r.get(5), r.weight), (None, None, 1));
    }
}
