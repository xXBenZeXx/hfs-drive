//! The journal protects a volume against power loss and pulled cables.
//!
//! Changes to the metadata are written to the journal first, as one transaction. Only when
//! that is safely on disk are they applied in place. If something goes wrong in between, the
//! next system that opens the drive (a Mac or this program) finishes the job from the journal.
//! The format is the one macOS uses.

use crate::bytes::{be16, be32};
use crate::device::BlockDevice;
use crate::error::{Error, Result};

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

/// Transactions that are waiting in a journal.
#[derive(Debug)]
pub struct Pending {
    lists: Vec<u64>,
    end: u64,
    sequence: u32,
    /// Part of the journal is unreadable. The volume may be inconsistent.
    pub damaged: bool,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.lists.is_empty()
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

    /// Reads one block list and checks everything in it. `None` means: no valid list here.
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
                let Some(target) = number.checked_mul(self.header_size) else { return Ok(None) };
                if flags & FLAG_CHECK_BLOCKS != 0 && sum != 0 {
                    let mut data = vec![0u8; len as usize];
                    self.read(dev, data_pos, &mut data)?;
                    if checksum(&data) != sum {
                        return Ok(None);
                    }
                }
                blocks.push((target, data_pos, len));
            }
            data_pos = self.wrap(data_pos + u64::from(len));
        }
        Ok(Some(List { sequence: o.r32(&b, ENTRY + 12), first: flags & FLAG_FIRST != 0, next: self.wrap(pos + used), used, blocks }))
    }

    /// Finds all complete transactions that have not been applied yet, following the same rules
    /// as macOS. It also accepts transactions behind the recorded end if they continue the
    /// numbering, because only the note about them may have been lost.
    pub fn pending(&self, dev: &dyn BlockDevice) -> Result<Pending> {
        let mut found =
            Pending { lists: Vec::new(), end: self.wrap(self.start), sequence: self.sequence, damaged: false };
        if self.is_empty() {
            return Ok(found);
        }
        let end = self.wrap(self.end);
        let mut pos = self.wrap(self.start);
        let (mut beyond, mut last, mut walked) = (false, 0u32, 0u64);
        // Position in `lists` where the transaction being read began.
        let mut txn = 0usize;
        while walked < self.size {
            let Some(list) = self.read_list(dev, pos)? else {
                if !beyond {
                    // The header promises more than there is. The transaction this list belongs
                    // to is incomplete and must not be applied halfway.
                    found.damaged = true;
                    found.lists.truncate(txn);
                }
                break;
            };
            if last != 0 && list.sequence != 0 && list.sequence != last && list.sequence != last.wrapping_add(1) {
                break;
            }
            if beyond && list.sequence == 0 {
                break; // written by a system without numbering, so nothing proves it is new
            }
            if list.first {
                txn = found.lists.len();
            }
            last = list.sequence;
            found.lists.push(pos);
            walked += list.used;
            pos = list.next;
            if pos == end {
                beyond = true;
            }
        }
        found.end = pos;
        if last != 0 {
            found.sequence = last;
        }
        Ok(found)
    }

    /// Hands out the waiting blocks in the order they were written: (place on the partition, contents).
    pub fn replay(&self, dev: &dyn BlockDevice, pending: &Pending, mut apply: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
        for &pos in &pending.lists {
            let list = self.read_list(dev, pos)?.ok_or_else(|| Error::corrupt("journal changed while reading it"))?;
            for (target, data_pos, len) in list.blocks {
                let mut data = vec![0u8; len as usize];
                self.read(dev, data_pos, &mut data)?;
                apply(target, &data)?;
            }
        }
        Ok(())
    }

    /// Notes that everything from [`Self::pending`] is applied and safely on disk.
    pub fn mark_replayed(&mut self, dev: &dyn BlockDevice, pending: &Pending) -> Result<()> {
        self.start = pending.end;
        self.end = pending.end;
        self.sequence = pending.sequence;
        self.write_header(dev)?;
        dev.flush()?;
        Ok(())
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
    /// (target on the partition, position in the journal, length)
    blocks: Vec<(u64, u64, u32)>,
}
