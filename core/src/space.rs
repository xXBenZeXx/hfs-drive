//! Free space: one bit per allocation block, set if the block is in use.

use crate::error::{Error, Result};
use crate::format::Extent;
use crate::volume::Volume;

/// Bytes of the map looked at in one step, and the blocks they stand for.
const CHUNK: usize = 4096;
const CHUNK_BLOCKS: u32 = CHUNK as u32 * 8;
/// How far to look for a gap that is large enough before settling for the best one so far.
const PATIENCE: u32 = 128 * CHUNK_BLOCKS;
/// How many gaps to compare at most, for volumes that are full of small ones.
const MAX_GAPS: u32 = 2000;

/// First bit at or after `from` that is set (`set`) or clear (`!set`).
fn find_bit(bytes: &[u8], from: u32, set: bool) -> Option<u32> {
    let flip = if set { 0 } else { 0xFF };
    let mut i = (from / 8) as usize;
    let mut b = (bytes.get(i)? ^ flip) & (0xFF >> (from % 8));
    while b == 0 {
        i += 1;
        b = bytes.get(i)? ^ flip;
    }
    Some(i as u32 * 8 + b.leading_zeros())
}

impl Volume {
    pub(crate) fn map_bytes(&mut self, off: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        for (pos, len) in self.bitmap.locate(self.bs, off, buf.len() as u64)? {
            self.cache.read(self.base + pos, &mut buf[done..done + len as usize])?;
            done += len as usize;
        }
        Ok(())
    }

    /// First block at or after `from` that is in use (or free), `limit` if there is none before it.
    fn next_block(&mut self, from: u32, limit: u32, used: bool) -> Result<u32> {
        let mut pos = from;
        let mut buf = [0u8; CHUNK];
        while pos < limit {
            let start = pos - pos % CHUNK_BLOCKS;
            let len = CHUNK.min((self.vh.total_blocks() - start).div_ceil(8) as usize);
            self.map_bytes(u64::from(start / 8), &mut buf[..len])?;
            if let Some(bit) = find_bit(&buf[..len], pos - start, used) {
                return Ok(limit.min(start + bit));
            }
            pos = start.saturating_add(CHUNK_BLOCKS);
        }
        Ok(limit)
    }

    /// If the block was freed since the last commit: the end of that stretch.
    fn quarantined_until(&self, block: u32) -> Option<u32> {
        let earlier = self.freed.range(..=block).next_back().map(|(_, &end)| end).filter(|&end| end > block);
        let now = self.freed_now.iter().find(|e| (e.start..e.start + e.count).contains(&block));
        earlier.or(now.map(|e| e.start + e.count))
    }

    /// First usable stretch at or after `from` and before `limit`, not longer than `want`.
    fn next_gap(&mut self, from: u32, limit: u32, want: u32) -> Result<Option<Extent>> {
        let mut pos = from;
        loop {
            let start = self.next_block(pos, limit, false)?;
            if start >= limit {
                return Ok(None);
            }
            if let Some(end) = self.quarantined_until(start) {
                pos = end;
                continue;
            }
            let mut end = self.next_block(start, limit.min(start.saturating_add(want)), true)?;
            if let Some((&s, _)) = self.freed.range(start..end).next() {
                end = s;
            }
            for e in &self.freed_now {
                if e.start > start {
                    end = end.min(e.start);
                }
            }
            return Ok(Some(Extent { start, count: end - start }));
        }
    }

    /// Reserves up to `want` blocks in one piece, directly at `goal` if possible.
    /// The number of blocks is a multiple of `granule`.
    pub(crate) fn allocate(&mut self, goal: Option<u32>, want: u32, granule: u32) -> Result<Extent> {
        let total = self.vh.total_blocks();
        debug_assert!(want >= granule && want.is_multiple_of(granule));
        let fit = |e: Extent| Extent { start: e.start, count: e.count - e.count % granule };
        if let Some(g) = goal.filter(|&g| g < total)
            && let Some(e) = self.next_gap(g, total.min(g.saturating_add(want)), want)?.map(fit)
            && e.start == g
            && e.count > 0
        {
            self.mark(e, true)?;
            return Ok(e);
        }
        let first = self.vh.next_allocation() % total;
        let mut best: Option<Extent> = None;
        let mut seen = 0;
        'search: for (from, to) in [(first, total), (0, first)] {
            let mut pos = from;
            while pos < to {
                let limit = to.min(pos.saturating_add(PATIENCE));
                while let Some(e) = self.next_gap(pos, limit, want)? {
                    let e = fit(e);
                    if e.count > best.map_or(0, |b| b.count) {
                        best = Some(e);
                    }
                    seen += 1;
                    if e.count == want || (seen >= MAX_GAPS && best.is_some()) {
                        break 'search;
                    }
                    pos = e.start + e.count.max(1);
                }
                if best.is_some() {
                    break 'search;
                }
                pos = limit;
            }
        }
        let e = best.ok_or(Error::NoSpace)?;
        self.mark(e, true)?;
        self.vh.set_next_allocation(if e.start + e.count < total { e.start + e.count } else { 0 });
        Ok(e)
    }

    /// Returns blocks. They become usable again after the next commit.
    pub(crate) fn release(&mut self, e: Extent) -> Result<()> {
        if e.count > 0 {
            self.mark(e, false)?;
            self.freed_now.push(e);
        }
        Ok(())
    }

    /// Sets or clears the bits of a stretch. Refuses if they are not in the expected state,
    /// because then the volume is damaged and writing on could destroy files.
    fn mark(&mut self, e: Extent, used: bool) -> Result<()> {
        let r = self.try_mark(e, used);
        self.is_space_wrong |= matches!(r, Err(Error::Corrupt(_)));
        r
    }

    fn try_mark(&mut self, e: Extent, used: bool) -> Result<()> {
        let end = e.start.checked_add(e.count).filter(|&x| x <= self.vh.total_blocks());
        let end = end.ok_or_else(|| Error::corrupt("extent lies outside of the volume"))?;
        let mut pos = e.start;
        while pos < end {
            let stop = end.min((pos - pos % CHUNK_BLOCKS).saturating_add(CHUNK_BLOCKS));
            let (first, last) = (pos / 8, (stop - 1) / 8);
            let mut buf = vec![0u8; (last - first + 1) as usize];
            self.map_bytes(u64::from(first), &mut buf)?;
            for (i, b) in buf.iter_mut().enumerate() {
                let byte_start = (first + i as u32) * 8;
                let from = pos.max(byte_start) - byte_start;
                let to = (stop - byte_start).min(8);
                let mask = ((0xFFu16 >> from) & (0xFF00u16 >> to)) as u8;
                if *b & mask != if used { 0 } else { mask } {
                    return Err(Error::corrupt("the free space map contradicts the files"));
                }
                *b ^= mask;
            }
            let mut done = 0;
            for (at, len) in self.bitmap.locate(self.bs, u64::from(first), buf.len() as u64)? {
                self.cache.write(self.base + at, &buf[done..done + len as usize])?;
                done += len as usize;
            }
            pos = stop;
        }
        let free = self.vh.free_blocks();
        let free = if used { free.checked_sub(e.count) } else { free.checked_add(e.count) };
        self.vh.set_free_blocks(free.ok_or_else(|| Error::corrupt("the number of free blocks is wrong"))?);
        self.vh_changed = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_are_found_across_bytes() {
        let map = [0b1110_0000, 0x00, 0b0011_1111, 0xFF, 0b1011_0110];
        assert_eq!(find_bit(&map, 0, true), Some(0));
        assert_eq!(find_bit(&map, 0, false), Some(3));
        assert_eq!(find_bit(&map, 3, true), Some(18));
        assert_eq!(find_bit(&map, 18, false), Some(33));
        assert_eq!(find_bit(&map, 34, false), Some(36));
        assert_eq!(find_bit(&map, 39, true), None);
        assert_eq!(find_bit(&map, 40, true), None);
    }
}
