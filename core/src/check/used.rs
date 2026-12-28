//! Sets of blocks. A large drive has billions of them, but mostly, neighbours are either all in use or all free.

use std::ops::Range;

/// Blocks are kept in chunks of this size. The bits for one of them fill 4 KB.
pub const CHUNK: u64 = 32_768;
const WORDS: usize = CHUNK as usize / 64;

/// One bit for every block of a chunk, the lowest one first.
pub type Bits = [u64; WORDS];

#[derive(Clone)]
enum Chunk {
    Empty,
    Some(Box<Bits>, u32),
    Full,
}

/// A set of blocks.
#[derive(Clone)]
pub struct Used {
    count: u64,
    chunks: Vec<Chunk>,
}

/// The bits from `from` up to `to` in a word.
fn mask(from: u64, to: u64) -> u64 {
    if from >= to { 0 } else { (!0 >> (64 - (to - from))) << from }
}

/// Calls `f` with every word that has something to do with a range of bits, and the part of it that belongs to the range.
fn words(range: Range<u64>, mut f: impl FnMut(usize, u64)) {
    for w in range.start / 64..range.end.div_ceil(64) {
        f(w as usize, mask(range.start.saturating_sub(w * 64), (range.end - w * 64).min(64)));
    }
}

/// Adds the blocks of a word to a list of ranges.
fn note(list: &mut Vec<Range<u64>>, first: u64, mut bits: u64) {
    while bits != 0 {
        let from = u64::from(bits.trailing_zeros());
        let len = u64::from((!(bits >> from)).trailing_zeros()).min(64 - from);
        let new = first + from..first + from + len;
        match list.last_mut() {
            Some(last) if last.end == new.start => last.end = new.end,
            _ => list.push(new),
        }
        bits &= !mask(from, from + len);
    }
}

impl Used {
    /// An empty set for a volume with so many blocks.
    pub fn new(count: u64) -> Used {
        Used { count, chunks: vec![Chunk::Empty; count.div_ceil(CHUNK) as usize] }
    }

    pub fn chunks(&self) -> u64 {
        self.chunks.len() as u64
    }

    /// The number of blocks in a chunk. The last one can be shorter.
    pub fn len_of(&self, chunk: u64) -> u64 {
        (self.count - chunk * CHUNK).min(CHUNK)
    }

    /// Adds blocks and returns the ones that were already in here. All of them have to exist.
    pub fn add(&mut self, blocks: Range<u64>) -> Vec<Range<u64>> {
        debug_assert!(blocks.end <= self.count);
        let (mut twice, mut at) = (Vec::new(), blocks.start);
        while at < blocks.end {
            let no = at / CHUNK;
            let (first, len) = (no * CHUNK, self.len_of(no));
            let (from, to) = (at - first, (blocks.end - first).min(CHUNK));
            let chunk = &mut self.chunks[no as usize];
            if let (Chunk::Empty, 0) = (&*chunk, from)
                && to == len
            {
                *chunk = Chunk::Full;
            } else if let Chunk::Full = chunk {
                match twice.last_mut() {
                    Some(Range { end, .. }) if *end == at => *end = first + to,
                    _ => twice.push(at..first + to),
                }
            } else {
                if let Chunk::Empty = chunk {
                    *chunk = Chunk::Some(Box::new([0; WORDS]), 0);
                }
                let Chunk::Some(bits, count) = chunk else { unreachable!() };
                words(from..to, |w, mask| {
                    note(&mut twice, first + w as u64 * 64, bits[w] & mask);
                    *count += (mask & !bits[w]).count_ones();
                    bits[w] |= mask;
                });
                if u64::from(*count) == len {
                    *chunk = Chunk::Full;
                }
            }
            at = first + to;
        }
        twice
    }

    /// Takes over a whole chunk from somewhere else, and returns how many of its blocks are in use.
    pub fn set(&mut self, no: u64, bits: &Bits) -> u64 {
        let (len, mut own, mut count) = (self.len_of(no), [0; WORDS], 0);
        words(0..len, |w, mask| {
            own[w] = bits[w] & mask;
            count += own[w].count_ones();
        });
        self.chunks[no as usize] = match u64::from(count) {
            0 => Chunk::Empty,
            n if n == len => Chunk::Full,
            _ => Chunk::Some(Box::new(own), count),
        };
        count.into()
    }

    /// The bits of a chunk.
    pub fn bits(&self, no: u64) -> Bits {
        match &self.chunks[no as usize] {
            Chunk::Empty => [0; WORDS],
            Chunk::Full => [!0; WORDS],
            Chunk::Some(bits, _) => **bits,
        }
    }

    /// Adds everything from another set, and returns what was already in here.
    pub fn add_all(&mut self, other: &Used) -> Vec<Range<u64>> {
        let mut twice = Vec::new();
        for no in 0..other.chunks() {
            let (first, mut some) = (no * CHUNK, Vec::new());
            match &other.chunks[no as usize] {
                Chunk::Empty => {}
                Chunk::Full => some.push(first..first + other.len_of(no)),
                Chunk::Some(bits, _) => bits.iter().enumerate().for_each(|(w, b)| note(&mut some, first + w as u64 * 64, *b)),
            }
            some.into_iter().for_each(|r| twice.extend(self.add(r)));
        }
        twice
    }

    /// The first of its ranges, up to so many.
    pub fn first(&self, most: usize) -> Vec<Range<u64>> {
        let mut out = Vec::new();
        for no in 0..self.chunks() {
            let first = no * CHUNK;
            match &self.chunks[no as usize] {
                Chunk::Empty => continue,
                Chunk::Full => out.push(first..first + self.len_of(no)),
                Chunk::Some(bits, _) => bits.iter().enumerate().for_each(|(w, b)| note(&mut out, first + w as u64 * 64, *b)),
            }
            if out.len() >= most {
                break;
            }
        }
        out.truncate(most);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.iter().all(|c| matches!(c, Chunk::Empty))
    }

    /// Whether any of these blocks is in here.
    pub fn touches(&self, blocks: Range<u64>) -> bool {
        let mut at = blocks.start;
        while at < blocks.end.min(self.count) {
            let no = at / CHUNK;
            let (first, to) = (no * CHUNK, (blocks.end - no * CHUNK).min(CHUNK));
            let mut is_there = matches!(self.chunks[no as usize], Chunk::Full);
            if let Chunk::Some(bits, _) = &self.chunks[no as usize] {
                words(at - first..to, |w, mask| is_there |= bits[w] & mask != 0);
            }
            if is_there {
                return true;
            }
            at = first + to;
        }
        false
    }

    /// Compares a chunk with what the volume says about it. Returns the blocks that are in here although they are free there, and
    /// how many are in use there although they are not in here.
    pub fn compare(&self, chunk: u64, marked: &Bits) -> (Vec<Range<u64>>, u64) {
        let (mut free, mut unknown) = (Vec::new(), 0);
        words(0..self.len_of(chunk), |w, mask| {
            let ours = match &self.chunks[chunk as usize] {
                Chunk::Empty => 0,
                Chunk::Full => !0,
                Chunk::Some(bits, _) => bits[w],
            };
            note(&mut free, chunk * CHUNK + w as u64 * 64, ours & !marked[w] & mask);
            unknown += u64::from((marked[w] & !ours & mask).count_ones());
        });
        (free, unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behaves_like_a_list_of_blocks() {
        const COUNT: u64 = 3 * CHUNK + 1000;
        let mut n = 98_765u64;
        let mut random = |below: u64| {
            n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (n >> 33) % below
        };
        let (mut used, mut list) = (Used::new(COUNT), vec![false; COUNT as usize]);
        let blocks = |r: &[Range<u64>]| r.iter().cloned().flatten().collect::<Vec<u64>>();
        for i in 0..400 {
            let len = if i % 10 == 0 { random(2 * CHUNK) } else { random(200) };
            let start = random(COUNT);
            let range = start..(start + len).min(COUNT);
            let twice: Vec<u64> = range.clone().filter(|&b| list[b as usize]).collect();
            assert_eq!(used.touches(range.clone()), !twice.is_empty(), "{range:?}");
            let found = used.add(range.clone());
            assert!(found.windows(2).all(|w| w[0].end < w[1].start), "{found:?} is in too many pieces");
            assert_eq!(blocks(&found), twice, "{range:?}");
            range.for_each(|b| list[b as usize] = true);
        }
        // What the volume says is a little different.
        for no in 0..used.chunks() {
            let first = no * CHUNK;
            let (mut marked, mut free, mut unknown) = ([0u64; WORDS], Vec::new(), 0);
            for b in 0..CHUNK {
                let is_used = list.get((first + b) as usize) == Some(&true);
                let is_marked = is_used != (random(50) == 0);
                marked[b as usize / 64] |= u64::from(is_marked) << (b % 64);
                if b < used.len_of(no) {
                    free.extend((is_used && !is_marked).then_some(first + b));
                    unknown += u64::from(is_marked && !is_used);
                }
            }
            let result = used.compare(no, &marked);
            assert_eq!((blocks(&result.0), result.1), (free, unknown));
        }
        // Everything once more is there twice, and nothing in an empty set.
        let mut same = Used::new(COUNT);
        (0..used.chunks()).for_each(|no| _ = same.set(no, &used.bits(no)));
        assert!((0..used.chunks()).all(|no| same.compare(no, &used.bits(no)) == (Vec::new(), 0) && used.compare(no, &same.bits(no)).0.is_empty()));
        let mut copy = Used::new(COUNT);
        assert!(copy.add_all(&used).is_empty());
        let all: Vec<u64> = (0..COUNT).filter(|&b| list[b as usize]).collect();
        assert_eq!(blocks(&copy.add_all(&used)), all);
    }

    #[test]
    fn full_chunks_need_no_space() {
        let mut used = Used::new(2 * CHUNK + 5);
        for b in (0..2 * CHUNK + 5).rev() {
            assert!(used.add(b..b + 1).is_empty());
        }
        assert!(used.chunks.iter().all(|c| matches!(c, Chunk::Full)));
        assert_eq!(used.add(10..2 * CHUNK + 5), std::slice::from_ref(&(10..2 * CHUNK + 5)));
        assert_eq!(used.compare(2, &[0; WORDS]), (vec![2 * CHUNK..2 * CHUNK + 5], 0));
        assert_eq!(used.compare(2, &[!0; WORDS]), (Vec::new(), 0));
        assert!(Used::new(0).chunks() == 0 && !Used::new(5).touches(0..5));
    }
}
