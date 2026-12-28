//! The journal protects a volume against power loss and pulled cables.
//!
//! Changes to the metadata are written to the journal first, as one transaction. Only when
//! that is safely on disk are they applied in place. If something goes wrong in between, the
//! next system that opens the drive (a Mac or this program) finishes the job from the journal.
//! The format is the one macOS uses.

use crate::bytes::{be16, be32};
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashMap};

const MAGIC: u32 = 0x4A4E_4C78; // "JNLx"
const ENDIAN: u32 = 0x1234_5678;
const HEADER_CHECKSUM_LEN: usize = 44;
const LIST_CHECKSUM_LEN: usize = 32;
const FLAG_CHECK_BLOCKS: u32 = 1;
const FLAG_FIRST: u32 = 2;
/// Size of one entry in a block list.
const ENTRY: usize = 16;

pub fn checksum(data: &[u8]) -> u32 {
    !data.iter().fold(0u32, |c, &b| (c << 8) ^ c.wrapping_add(u32::from(b)))
}

/// Numbers in the journal follow the processor of the Mac that wrote it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Order {
    big: bool,
}

impl Order {
    fn r16(self, b: &[u8], o: usize) -> u16 {
        let v = be16(b, o);
        if self.big { v } else { v.swap_bytes() }
    }
    fn r32(self, b: &[u8], o: usize) -> u32 {
        let v = be32(b, o);
        if self.big { v } else { v.swap_bytes() }
    }
    fn r64(self, b: &[u8], o: usize) -> u64 {
        let (hi, lo) = if self.big { (o, o + 4) } else { (o + 4, o) };
        (u64::from(self.r32(b, hi)) << 32) | u64::from(self.r32(b, lo))
    }
    fn w16(self, b: &mut [u8], o: usize, v: u16) {
        b[o..o + 2].copy_from_slice(&if self.big { v.to_be_bytes() } else { v.to_le_bytes() })
    }
    fn w32(self, b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&if self.big { v.to_be_bytes() } else { v.to_le_bytes() })
    }
    fn w64(self, b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&if self.big { v.to_be_bytes() } else { v.to_le_bytes() })
    }
}

pub struct Journal {
    /// Where the journal starts on the partition.
    base: u64,
    size: u64,
    order: Order,
    /// Unit of all positions, normally the sector size.
    header_size: u64,
    list_size: u64,
    start: u64,
    end: u64,
    sequence: u32,
}

/// Changes in the order in which they were made: places on the partition and their new contents.
#[derive(Debug, Default)]
struct Changes {
    all: BTreeMap<usize, (u64, Vec<u8>)>,
    /// The last one for every place of a certain length. Many places change again and again.
    latest: HashMap<(u64, usize), usize>,
}

impl Extend<(u64, Vec<u8>)> for Changes {
    fn extend<T: IntoIterator<Item = (u64, Vec<u8>)>>(&mut self, new: T) {
        for (at, data) in new {
            let n = self.all.last_key_value().map_or(0, |(n, _)| n + 1);
            if let Some(old) = self.latest.insert((at, data.len()), n) {
                self.all.remove(&old);
            }
            self.all.insert(n, (at, data));
        }
    }
}

/// Transactions that are waiting in a journal. All of their contents are here, because a disk that is failing may not be able to
/// read them again, and they must not get to their places halfway.
#[derive(Debug)]
pub struct Pending {
    changes: Changes,
    end: u64,
    sequence: u32,
    /// Why there are no more of them, although there should be. The volume may be inconsistent.
    pub problem: Option<Error>,
}

impl Pending {
    /// Hands out the changes in their order: (place on the partition, contents).
    pub fn apply(&self, mut change: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
        self.changes.all.values().try_for_each(|(at, data)| change(*at, data))
    }
}

/// macOS refuses journals beyond this size as well.
const MAX_SIZE: u64 = 1 << 30;

impl Journal {
    pub fn load(dev: &dyn BlockDevice, base: u64, size: u64) -> Result<Self> {
        let bad = |what: &str| Error::Corrupt(format!("journal: {what}"));
        let mut h = [0u8; 512];
        dev.read_at(base, &mut h)?;
        let order = match be32(&h, 0) {
            MAGIC => Order { big: true },
            m if m == MAGIC.swap_bytes() => Order { big: false },
            _ => return Err(bad("no header")),
        };
        let stored = order.r32(&h, 36);
        let mut summed = h;
        summed[36..40].fill(0);
        if checksum(&summed[..HEADER_CHECKSUM_LEN]) != stored {
            return Err(bad("header checksum is wrong"));
        }
        let j = Journal {
            base,
            size: order.r64(&h, 24),
            order,
            start: order.r64(&h, 8),
            end: order.r64(&h, 16),
            list_size: u64::from(order.r32(&h, 32)),
            header_size: u64::from(order.r32(&h, 40)),
            sequence: order.r32(&h, 44),
        };
        if order.r32(&h, 4) != ENDIAN || j.size > size || j.size > MAX_SIZE {
            return Err(bad("header is damaged"));
        }
        if !j.header_size.is_power_of_two() || !(512..=65536).contains(&j.header_size) {
            return Err(bad("impossible header size"));
        }
        if j.list_size < 512 || j.list_size > j.size / 2 || !j.list_size.is_multiple_of(j.header_size) {
            return Err(bad("impossible block list size"));
        }
        for p in [j.start, j.end] {
            if p < j.header_size || p > j.size || !p.is_multiple_of(512) {
                return Err(bad("impossible position"));
            }
        }
        Ok(j)
    }

    /// Creates an empty journal the way macOS does for volumes that were just formatted.
    pub fn create(dev: &dyn BlockDevice, base: u64, size: u64) -> Result<Self> {
        let sector = u64::from(dev.sector_size()).max(512);
        let mut old = [0u8; 512];
        dev.read_at(base, &mut old)?;
        // Leftovers of an earlier journal must never look like a continuation of this one.
        let sequence = match be32(&old, 0) {
            m if m == MAGIC.swap_bytes() => Order { big: false }.r32(&old, 44),
            MAGIC => Order { big: true }.r32(&old, 44),
            _ => crate::format::mac_now(),
        };
        let sequence = sequence.wrapping_add((size / sector) as u32).wrapping_add(0x4000) & 0x00FF_FFFF;
        let buffer = (size / 2).min(1024 * 1024);
        let list_size = (buffer / sector * ENTRY as u64).max(sector).next_multiple_of(sector);
        let j = Journal {
            base,
            size,
            order: Order { big: false },
            header_size: sector,
            list_size,
            start: sector,
            end: sector,
            sequence,
        };
        j.write_header(dev)?;
        dev.flush()?;
        Ok(j)
    }

    pub fn is_empty(&self) -> bool {
        self.wrap(self.start) == self.wrap(self.end)
    }

    /// Declares the contents worthless, because someone changed the volume without using the journal.
    pub fn discard(&mut self, dev: &dyn BlockDevice) -> Result<()> {
        self.start = self.end;
        self.sequence = self.sequence.wrapping_add((self.size / self.header_size) as u32) & 0x00FF_FFFF;
        self.write_header(dev)?;
        dev.flush()?;
        Ok(())
    }

    /// How many bytes a transaction may have at most.
    pub fn capacity(&self) -> u64 {
        self.size - self.header_size - 512
    }

    fn wrap(&self, pos: u64) -> u64 {
        if pos >= self.size { self.header_size + (pos - self.size) } else { pos }
    }

    fn read(&self, dev: &dyn BlockDevice, mut pos: u64, mut buf: &mut [u8]) -> Result<u64> {
        while !buf.is_empty() {
            pos = self.wrap(pos);
            let n = ((self.size - pos) as usize).min(buf.len());
            dev.read_at(self.base + pos, &mut buf[..n])?;
            buf = &mut buf[n..];
            pos += n as u64;
        }
        Ok(self.wrap(pos))
    }

    fn write(&self, dev: &dyn BlockDevice, mut pos: u64, mut data: &[u8]) -> Result<u64> {
        while !data.is_empty() {
            pos = self.wrap(pos);
            let n = ((self.size - pos) as usize).min(data.len());
            dev.write_at(self.base + pos, &data[..n])?;
            data = &data[n..];
            pos += n as u64;
        }
        Ok(self.wrap(pos))
    }

    fn write_header(&self, dev: &dyn BlockDevice) -> Result<()> {
        let mut h = vec![0u8; self.header_size as usize];
        let o = self.order;
        o.w32(&mut h, 0, MAGIC);
        o.w32(&mut h, 4, ENDIAN);
        o.w64(&mut h, 8, self.start);
        o.w64(&mut h, 16, self.end);
        o.w64(&mut h, 24, self.size);
        o.w32(&mut h, 32, self.list_size as u32);
        o.w32(&mut h, 40, self.header_size as u32);
        o.w32(&mut h, 44, self.sequence);
        let sum = checksum(&h[..HEADER_CHECKSUM_LEN]);
        o.w32(&mut h, 36, sum);
        dev.write_at(self.base, &h)?;
        Ok(())
    }

    /// Reads one block list. `None` means: no valid list here.
    fn read_list(&self, dev: &dyn BlockDevice, pos: u64) -> Result<Option<List>> {
        let o = self.order;
        let mut b = vec![0u8; self.list_size as usize];
        let mut data_pos = self.read(dev, pos, &mut b)?;
        let stored = o.r32(&b, 8);
        let mut summed: [u8; LIST_CHECKSUM_LEN] = b[..LIST_CHECKSUM_LEN].try_into().expect("fixed length");
        summed[8..12].fill(0);
        if checksum(&summed) != stored {
            return Ok(None);
        }
        let (max, count) = (o.r16(&b, 0) as usize, o.r16(&b, 2) as usize);
        let used = u64::from(o.r32(&b, 4));
        let flags = o.r32(&b, 12);
        let room = b.len() / ENTRY - 1;
        if count == 0 || count > max || count > room || used < self.list_size || used > self.size {
            return Ok(None);
        }
        let mut blocks = Vec::with_capacity(count);
        let mut total = self.list_size;
        for i in 1..count {
            let e = &b[ENTRY + i * ENTRY..ENTRY + (i + 1) * ENTRY];
            let (number, len, sum) = (o.r64(e, 0), o.r32(e, 8), o.r32(e, 12));
            total += u64::from(len);
            if len == 0 || total > used {
                return Ok(None);
            }
            // Blocks that were freed again before the commit are marked with -1.
            if number != u64::MAX {
                let exists = |t: &u64| t.checked_add(len.into()).is_some_and(|end| end <= dev.size());
                let Some(target) = number.checked_mul(self.header_size).filter(exists) else { return Ok(None) };
                let sum = Some(sum).filter(|&s| flags & FLAG_CHECK_BLOCKS != 0 && s != 0);
                blocks.push(Changed { target, pos: data_pos, len, sum });
            }
            data_pos = self.wrap(data_pos + u64::from(len));
        }
        Ok(Some(List { sequence: o.r32(&b, ENTRY + 12), first: flags & FLAG_FIRST != 0, next: self.wrap(pos + used), used, blocks }))
    }

    fn contents(&self, dev: &dyn BlockDevice, c: &Changed) -> Result<Vec<u8>> {
        let mut data = vec![0u8; c.len as usize];
        self.read(dev, c.pos, &mut data)?;
        if c.sum.is_some_and(|s| checksum(&data) != s) { Err(damaged()) } else { Ok(data) }
    }

    /// Finds all complete transactions that have not been applied yet, following the same rules
    /// as macOS. It also accepts transactions behind the recorded end if they continue the
    /// numbering, because only the note about them may have been lost.
    pub fn pending(&self, dev: &dyn BlockDevice) -> Pending {
        let mut found =
            Pending { changes: Changes::default(), end: self.wrap(self.start), sequence: self.sequence, problem: None };
        if self.is_empty() {
            return found;
        }
        let end = self.wrap(self.end);
        let mut pos = self.wrap(self.start);
        let (mut beyond, mut last, mut walked) = (false, 0u32, 0u64);
        // What the transaction that is being read has changed so far. It only counts as a whole.
        let mut unfinished: Vec<(u64, Vec<u8>)> = Vec::new();
        while walked < self.size {
            let is_next = |n: u32| last == 0 || n == 0 || n == last || n == last.wrapping_add(1);
            let list = match self.read_list(dev, pos).and_then(|l| l.filter(|l| is_next(l.sequence)).ok_or_else(damaged)) {
                Ok(list) => list,
                // Behind the recorded end, nothing has to be there.
                Err(Error::Corrupt(_)) if beyond => break,
                Err(e) => {
                    // The header promises more than there is, or nobody can tell whether there is more. This list could belong
                    // to the transaction before it, and that must not be applied halfway.
                    unfinished.clear();
                    found.problem = Some(e);
                    break;
                }
            };
            if beyond && list.sequence == 0 {
                break; // written by a system without numbering, so nothing proves it is new
            }
            if list.first {
                found.changes.extend(unfinished.drain(..));
            }
            match list.blocks.iter().map(|c| Ok((c.target, self.contents(dev, c)?))).collect::<Result<Vec<_>>>() {
                Ok(new) => unfinished.extend(new),
                Err(e) => {
                    unfinished.clear();
                    found.problem = Some(e).filter(|e| !beyond || matches!(e, Error::Io(_)));
                    break;
                }
            }
            last = list.sequence;
            walked += list.used;
            pos = list.next;
            if pos == end {
                // The header knows that everything up to here is finished, and nothing behind it can change that.
                beyond = true;
                found.changes.extend(unfinished.drain(..));
            }
        }
        found.changes.extend(unfinished);
        found.end = pos;
        if last != 0 {
            found.sequence = last;
        }
        found
    }

    /// Notes that everything from [`Self::pending`] is applied and safely on disk.
    pub fn mark_replayed(&mut self, dev: &dyn BlockDevice, pending: &Pending) -> Result<()> {
        let before = (self.start, self.end, self.sequence);
        (self.start, self.end, self.sequence) = (pending.end, pending.end, pending.sequence);
        let r = self.write_header(dev).and_then(|()| Ok(dev.flush()?));
        if r.is_err() {
            // It has to be done again.
            (self.start, self.end, self.sequence) = before;
        }
        r
    }

    /// Bytes a transaction with these blocks occupies.
    pub fn needed(&self, blocks: &[(u64, Vec<u8>)]) -> u64 {
        let lists = blocks.len().div_ceil(self.blocks_per_list()) as u64;
        lists * self.list_size + blocks.iter().map(|(_, d)| d.len() as u64).sum::<u64>()
    }

    fn blocks_per_list(&self) -> usize {
        // One entry is lost to the list's own header and one is reserved by the format.
        (self.list_size / ENTRY as u64 - 1).min(self.size / self.header_size).min(u64::from(u16::MAX)) as usize - 1
    }

    /// Makes the changes permanent. When this returns, they survive a power loss even though
    /// they have not been applied in place yet.
    pub fn commit(&mut self, dev: &dyn BlockDevice, blocks: &[(u64, Vec<u8>)]) -> Result<()> {
        if self.needed(blocks) > self.capacity() {
            return Err(Error::corrupt("journal: transaction is too large"));
        }
        let o = self.order;
        let sequence = self.sequence.wrapping_add(1).max(1);
        let mut pos = self.wrap(self.end);
        for (i, group) in blocks.chunks(self.blocks_per_list()).enumerate() {
            let mut b = vec![0u8; self.list_size as usize];
            let used = self.list_size + group.iter().map(|(_, d)| d.len() as u64).sum::<u64>();
            let max = (self.list_size / ENTRY as u64 - 1).min(self.size / self.header_size).min(u64::from(u16::MAX));
            o.w16(&mut b, 0, max as u16);
            o.w16(&mut b, 2, group.len() as u16 + 1);
            o.w32(&mut b, 4, used as u32);
            o.w32(&mut b, 12, FLAG_CHECK_BLOCKS | if i == 0 { FLAG_FIRST } else { 0 });
            o.w32(&mut b, ENTRY + 12, sequence);
            for (k, (off, data)) in group.iter().enumerate() {
                debug_assert!(off.is_multiple_of(self.header_size) && (data.len() as u64).is_multiple_of(self.header_size));
                let e = ENTRY + (k + 1) * ENTRY;
                o.w64(&mut b, e, off / self.header_size);
                o.w32(&mut b, e + 8, data.len() as u32);
                o.w32(&mut b, e + 12, checksum(data));
            }
            let sum = checksum(&b[..LIST_CHECKSUM_LEN]);
            o.w32(&mut b, 8, sum);
            for (_, data) in group {
                b.extend_from_slice(data);
            }
            pos = self.write(dev, pos, &b)?;
        }
        dev.flush()?;
        self.end = pos;
        self.sequence = sequence;
        self.write_header(dev)?;
        dev.flush()?;
        Ok(())
    }

    /// Notes that the last transaction has been applied in place and is safely on disk.
    pub fn applied(&mut self, dev: &dyn BlockDevice) -> Result<()> {
        self.start = self.end;
        self.write_header(dev)
    }

    /// Smallest unit the journal can address.
    pub fn unit(&self) -> u64 {
        self.header_size
    }
}

struct List {
    sequence: u32,
    first: bool,
    next: u64,
    used: u64,
    blocks: Vec<Changed>,
}

/// New contents for a place on the partition.
struct Changed {
    target: u64,
    /// Where they are in the journal.
    pos: u64,
    len: u32,
    /// Their checksum. Old Macs did not note any.
    sum: Option<u32>,
}

fn damaged() -> Error {
    Error::corrupt("journal: a part of it is damaged")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::RwLock;

    struct Disk(RwLock<Vec<u8>>);
    impl BlockDevice for Disk {
        fn size(&self) -> u64 {
            self.0.read().unwrap().len() as u64
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, o: u64, b: &mut [u8]) -> std::io::Result<()> {
            b.copy_from_slice(&self.0.read().unwrap()[o as usize..o as usize + b.len()]);
            Ok(())
        }
        fn write_at(&self, o: u64, b: &[u8]) -> std::io::Result<()> {
            self.0.write().unwrap()[o as usize..o as usize + b.len()].copy_from_slice(b);
            Ok(())
        }
    }

    const SIZE: u64 = 256 * 1024;

    /// A journal whose lists are so short that a larger transaction needs two of them, and three transactions with 10, 40 and
    /// 5 blocks. Also returns where each of them begins, and where the last one ends.
    fn three_transactions() -> (Disk, Vec<u64>) {
        let disk = Disk(RwLock::new(vec![0; SIZE as usize]));
        let mut j = Journal { list_size: 512, ..Journal::create(&disk, 0, SIZE).unwrap() };
        let mut places = vec![j.end];
        for (n, count) in [(1, 10), (2, 40), (3, 5)] {
            let blocks: Vec<(u64, Vec<u8>)> = (0..count).map(|i| (i * 512, vec![n; 512])).collect();
            j.commit(&disk, &blocks).unwrap();
            places.push(j.end);
        }
        (disk, places)
    }

    /// Which transactions count: the last one of each block, and whether some are lost.
    fn found(disk: &Disk) -> (Vec<u8>, bool) {
        let j = Journal::load(disk, 0, SIZE).unwrap();
        let (pending, mut blocks) = (j.pending(disk), vec![0; 40]);
        pending.apply(|at, data| { blocks[at as usize / 512] = data[0]; Ok(()) }).unwrap();
        (blocks, pending.problem.is_some())
    }

    fn all(ones: usize, twos: usize, threes: usize) -> Vec<u8> {
        (0..40).map(|i| if i < threes { 3 } else if i < twos { 2 } else if i < ones { 1 } else { 0 }).collect()
    }

    #[test]
    fn a_transaction_counts_completely_or_not_at_all() {
        let (disk, places) = three_transactions();
        assert_eq!(found(&disk), (all(10, 40, 5), false));
        // The second one has two lists: 30 blocks belong to the first one, and 10 to the other one.
        let second = places[1] + 512 + 30 * 512;
        let bad = |at: u64| {
            let (disk, _) = three_transactions();
            disk.write_at(at, &[9; 512]).unwrap();
            found(&disk)
        };
        // Without a list, nobody knows whether it belongs to the transaction before it.
        assert_eq!(bad(places[0]), (all(0, 0, 0), true));
        assert_eq!(bad(places[0] + 512), (all(0, 0, 0), true));
        assert_eq!(bad(places[1]), (all(0, 0, 0), true));
        assert_eq!(bad(places[1] + 512), (all(10, 0, 0), true));
        assert_eq!(bad(second), (all(10, 0, 0), true));
        assert_eq!(bad(second + 512), (all(10, 0, 0), true), "the first half of it must not count");
        assert_eq!(bad(places[2]), (all(10, 0, 0), true));
        assert_eq!(bad(places[2] + 512), (all(10, 40, 0), true));
    }

    /// The note about the end of a transaction is written last. If only that is missing, all of it is there and counts. But if
    /// its second half is missing as well, nothing of it does, and nothing that was finished is lost.
    #[test]
    fn a_transaction_behind_the_end() {
        for (is_half, wanted) in [(false, all(10, 40, 5)), (true, all(10, 0, 0))] {
            let (disk, places) = three_transactions();
            let mut j = Journal::load(&disk, 0, SIZE).unwrap();
            j.end = places[1];
            j.write_header(&disk).unwrap();
            if is_half {
                disk.write_at(places[1] + 512 + 31 * 512, &[9; 512]).unwrap();
            }
            assert_eq!(found(&disk), (wanted, false), "{is_half}");
        }
    }

    /// What should be in a place has never arrived there, and something old is still in it.
    #[test]
    fn an_old_list_in_the_middle() {
        let (disk, places) = three_transactions();
        let mut old = [0; 512];
        disk.read_at(places[1], &mut old).unwrap();
        // Its number is an older one. The checksum covers it.
        let o = Order { big: false };
        o.w32(&mut old, ENTRY + 12, 77);
        o.w32(&mut old, 8, 0);
        let sum = checksum(&old[..LIST_CHECKSUM_LEN]);
        o.w32(&mut old, 8, sum);
        disk.write_at(places[1], &old).unwrap();
        assert_eq!(found(&disk), (all(0, 0, 0), true));
    }
}
