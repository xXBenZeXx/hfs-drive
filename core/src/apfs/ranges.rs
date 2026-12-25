//! Stretches of blocks, for example those that were freed lately.

use std::collections::BTreeMap;

/// Stretches that neither overlap nor touch each other, each with its first block and the one behind it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    /// The stretch a block belongs to.
    pub fn find(&self, block: u64) -> Option<(u64, u64)> {
        self.0.range(..=block).next_back().map(|(&s, &e)| (s, e)).filter(|&(_, e)| block < e)
    }

    /// Whether any block from `start` up to `end` is in here.
    pub fn touches(&self, start: u64, end: u64) -> bool {
        self.0.range(..end).next_back().is_some_and(|(_, &e)| e > start)
    }

    /// Adds blocks that are not in here yet.
    pub fn insert(&mut self, start: u64, end: u64) {
        debug_assert!(start < end && !self.touches(start, end));
        let (mut start, mut end) = (start, end);
        if let Some((&s, &e)) = self.0.range(..start).next_back()
            && e == start
        {
            start = s;
        }
        if let Some(e) = self.0.remove(&end) {
            end = e;
        }
        self.0.insert(start, end);
    }

    /// Removes blocks, no matter whether all of them are in here.
    pub fn remove(&mut self, start: u64, end: u64) {
        while let Some((&s, &e)) = self.0.range(..end).next_back().filter(|&(_, &e)| e > start) {
            self.0.remove(&s);
            if e > end {
                self.0.insert(end, e);
            }
            if s < start {
                self.0.insert(s, start);
                break;
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.0.iter().map(|(&s, &e)| (s, e))
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Goes through `start` up to `end` in pieces that are completely in here or not at all.
    pub fn split(&self, start: u64, end: u64) -> Vec<(u64, u64, bool)> {
        let (mut out, mut at) = (Vec::new(), start);
        while at < end {
            let (until, inside) = match self.find(at) {
                Some((_, e)) => (e, true),
                None => (self.0.range(at..).next().map_or(end, |(&s, _)| s), false),
            };
            out.push((at, until.min(end), inside));
            at = until;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behaves_like_a_list_of_blocks() {
        let (mut r, mut list) = (Ranges::default(), [false; 64]);
        let mut n = 12345u64;
        for _ in 0..20_000 {
            n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let (start, len) = ((n >> 33) % 60, 1 + (n >> 41) % 4);
            let (s, e) = (start as usize, (start + len) as usize);
            assert_eq!(r.touches(start, start + len), list[s..e].contains(&true));
            let pieces = r.split(start, start + len);
            assert!(pieces.iter().all(|&(a, b, inside)| a < b && list[a as usize..b as usize].iter().all(|&x| x == inside)));
            assert_eq!(pieces.iter().map(|p| p.1 - p.0).sum::<u64>(), len);
            if n >> 60 & 1 == 0 {
                r.remove(start, start + len);
                list[s..e].fill(false);
            } else if !r.touches(start, start + len) {
                r.insert(start, start + len);
                list[s..e].fill(true);
            }
            let blocks: Vec<u64> = r.iter().flat_map(|(a, b)| a..b).collect();
            assert!(blocks.iter().copied().eq((0..64).filter(|&i| list[i as usize])));
            // Stretches that touch each other are one.
            assert!(r.iter().zip(r.iter().skip(1)).all(|(a, b)| a.1 < b.0));
        }
    }
}
