//! What a drive says about its own hardware. Hard disks and SSDs count how many places do not work any more, how warm they are,
//! and how long they have been running. Sticks and cards know nothing of that kind.
//!
//! This is only about the meaning of what they say. The questions are in [`crate::disk`].

use hfsplus::bytes::le16;

/// The state of the hardware, as far as the drive knows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Health {
    /// The drive itself expects to fail soon, or does not take anything new any more.
    pub is_failing: bool,
    /// So many places cannot be read at the moment.
    pub unreadable: u64,
    /// For so many bad places, the drive uses others now. Most drives have some of them after a while.
    pub replaced: u64,
    /// How often something could not be read or written so far.
    pub errors: u64,
    pub is_too_hot: bool,
    /// How much of the life span that the manufacturer expects is over, in percent. Nobody has to stop at 100.
    pub used: Option<u8>,
    /// In degrees Celsius.
    pub temperature: Option<i16>,
    /// How long it has been running altogether.
    pub hours: Option<u64>,
}

/// Blocks with facts about a drive have this size.
pub const BLOCK: usize = 512;
type Block = [u8; BLOCK];

impl Health {
    /// Somebody should save everything as long as that is possible.
    pub fn is_bad(&self) -> bool {
        self.is_failing || self.unreadable > 0
    }
}

/// Whether a drive with ATA commands counts anything at all. `about` is the answer to the question what it is.
pub fn is_counting(about: &Block) -> bool {
    let word = |n: usize| le16(about, 2 * n);
    let is_ata = word(0) & 0x8000 == 0;
    // It can do that, and nobody has switched it off. The two highest bits only say that these words mean anything.
    is_ata && word(83) >> 14 == 1 && word(82) & 1 != 0 && word(85) & 1 != 0
}

/// All bytes together, without what does not fit into one. In a block that arrived as the drive has sent it, that is 0.
fn sum(b: &Block) -> u8 {
    b.iter().fold(0, |s, &v| s.wrapping_add(v))
}

/// The state of a drive with ATA commands: what it has counted, and from which value on that is too bad.
pub fn of_ata(counted: &Block, limits: &Block) -> Option<Health> {
    const ROWS: usize = 30;
    const ROW: usize = 12;
    if sum(counted) != 0 {
        return None;
    }
    let rows = |b: &Block| b[2..2 + ROWS * ROW].chunks_exact(ROW).filter(|r| r[0] != 0).map(|r| r.try_into().unwrap()).collect::<Vec<[u8; ROW]>>();
    let (rows, limits) = (rows(counted), if sum(limits) == 0 { rows(limits) } else { Vec::new() });
    if rows.is_empty() {
        return None;
    }
    // Everything else that some manufacturers put into the same number is in the higher bytes.
    let raw = |id: u8, bytes: usize| rows.iter().find(|r| r[0] == id).map(|r| r[5..5 + bytes].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b)));
    // A drive that counts something else in there would have more bad places than places.
    let places = |id: u8, bytes: usize| raw(id, bytes).filter(|&n| n < 1 << 31).unwrap_or(0);
    let is_too_bad = |r: &[u8; ROW]| {
        let limit = limits.iter().find(|l| l[0] == r[0]).map_or(0, |l| l[1]);
        // Only some of the values are about failing. The others are about getting old.
        r[1] & 1 != 0 && limit != 0 && r[3] <= limit
    };
    let temperature = [194, 190].iter().find_map(|&id| raw(id, 1).filter(|t| (1..100).contains(t)));
    Some(Health {
        is_failing: rows.iter().any(is_too_bad),
        unreadable: places(197, 4).max(places(198, 4)),
        replaced: places(5, 2),
        temperature: temperature.map(|t| t as i16),
        hours: raw(9, 3).filter(|&h| h > 0 && h < 300_000),
        ..Health::default()
    })
}

/// The state of a drive with NVMe commands.
pub fn of_nvme(log: &Block) -> Option<Health> {
    // Some virtual drives send a list with nothing in it.
    if log.iter().all(|&b| b == 0) {
        return None;
    }
    let long = |at: usize| u64::try_from(u128::from_le_bytes(log[at..at + 16].try_into().unwrap())).unwrap_or(u64::MAX);
    // Bit by bit: not enough spare places, too hot or too cold, not reliable, only for reading, no protection against a power cut.
    let warnings = log[0];
    let kelvin = le16(log, 1);
    Some(Health {
        is_failing: warnings & 0b1_1101 != 0,
        errors: long(160),
        is_too_hot: warnings & 0b10 != 0 && kelvin > 273,
        used: Some(log[5]),
        temperature: (200..400).contains(&kelvin).then(|| kelvin as i16 - 273),
        hours: Some(long(128)).filter(|&h| h > 0),
        ..Health::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hfsplus::bytes::{put_le16, put_le32};

    /// Rows with number, flags, value now, and what was counted.
    fn counted(rows: &[(u8, u8, u8, u64)]) -> Block {
        let mut b = [0; BLOCK];
        for (r, (id, flags, now, raw)) in b[2..].chunks_mut(12).zip(rows) {
            (r[0], r[1], r[3], r[4]) = (*id, *flags, *now, *now);
            r[5..11].copy_from_slice(&raw.to_le_bytes()[..6]);
        }
        b[511] = 0u8.wrapping_sub(sum(&b));
        b
    }

    fn limits(rows: &[(u8, u8)]) -> Block {
        let mut b = [0; BLOCK];
        b[2..].chunks_mut(12).zip(rows).for_each(|(r, (id, limit))| (r[0], r[1]) = (*id, *limit));
        b[511] = 0u8.wrapping_sub(sum(&b));
        b
    }

    #[test]
    fn a_hard_disk_tells_how_it_is() {
        let limits = limits(&[(1, 51), (5, 140), (9, 0), (190, 45), (197, 0), (198, 0)]);
        let usual = [(1, 0x2F, 200, 0), (5, 0x33, 200, 0), (9, 0x32, 60, 29_876), (194, 0x22, 115, 35), (197, 0x32, 200, 0), (198, 0x30, 100, 0)];
        let good = of_ata(&counted(&usual), &limits).unwrap();
        assert_eq!(good, Health { temperature: Some(35), hours: Some(29_876), ..Health::default() });
        assert!(!good.is_bad());

        let with = |row: usize, new: (u8, u8, u8, u64)| {
            let mut rows = usual;
            rows[row] = new;
            of_ata(&counted(&rows), &limits).unwrap()
        };
        // Replaced places are not lost.
        let replaced = with(1, (5, 0x33, 199, 8));
        assert!(replaced.replaced == 8 && !replaced.is_bad());
        assert!(with(4, (197, 0x32, 200, 3)).unreadable == 3 && with(5, (198, 0x30, 100, 5)).is_bad());
        // The value has reached its limit.
        assert!(with(1, (5, 0x33, 140, 1900)).is_failing && !with(1, (5, 0x33, 141, 1900)).is_failing);
        // This one is only about its age, and one without a limit never fails.
        assert!(!with(3, (190, 0x22, 44, 56)).is_failing && !with(2, (9, 0x33, 0, 1)).is_failing);
    }

    #[test]
    fn numbers_with_something_else_in_them() {
        let nothing = [0; BLOCK];
        // The higher bytes have minutes, the lowest and highest temperature, or other counters.
        let h = of_ata(&counted(&[(5, 0x33, 100, 0x2000_0007_0008), (9, 0x32, 90, 0x3B_0000_1234), (194, 0x22, 64, 0x2D_0012_0024)]), &nothing).unwrap();
        assert_eq!(h, Health { replaced: 8, temperature: Some(36), hours: Some(0x1234), ..Health::default() });
        assert_eq!(of_ata(&counted(&[(5, 0x33, 100, 0x7_0008)]), &nothing).unwrap().replaced, 8);
        let odd = of_ata(&counted(&[(9, 0x32, 1, 0xFF_FFFF), (190, 0x22, 1, 0), (194, 0x22, 1, 0xFF), (197, 0x32, 100, 0xFFFF_FFFF)]), &nothing).unwrap();
        assert_eq!(odd, Health::default());
        // Only the second place for the temperature makes sense.
        assert_eq!(of_ata(&counted(&[(190, 0x22, 70, 30), (194, 0x22, 70, 0)]), &nothing).unwrap().temperature, Some(30));
        // Without usable limits, nothing can have reached them.
        let mut broken = limits(&[(5, 200)]);
        broken[511] ^= 1;
        assert!(!of_ata(&counted(&[(5, 0x33, 100, 0)]), &broken).unwrap().is_failing);
    }

    #[test]
    fn nothing_is_made_up() {
        assert!(of_ata(&[0; BLOCK], &[0; BLOCK]).is_none() && of_nvme(&[0; BLOCK]).is_none());
        let mut damaged = counted(&[(5, 0x33, 100, 1)]);
        damaged[7] ^= 1;
        assert!(of_ata(&damaged, &[0; BLOCK]).is_none());

        let mut about = [0; BLOCK];
        assert!(!is_counting(&about));
        put_le16(&mut about, 166, 0x4000);
        put_le16(&mut about, 164, 1);
        assert!(!is_counting(&about), "it is switched off");
        put_le16(&mut about, 170, 1);
        assert!(is_counting(&about));
        put_le16(&mut about, 0, 0x8000);
        assert!(!is_counting(&about), "it is something else");
        assert!(!is_counting(&[0xFF; BLOCK]));
    }

    #[test]
    fn an_ssd_tells_how_it_is() {
        let mut log = [0; BLOCK];
        put_le16(&mut log, 1, 273 + 41);
        (log[3], log[4], log[5]) = (100, 10, 3);
        put_le32(&mut log, 128, 1234);
        let good = Health { used: Some(3), temperature: Some(41), hours: Some(1234), ..Health::default() };
        assert_eq!(of_nvme(&log), Some(good));
        put_le32(&mut log, 160, 2);
        assert_eq!(of_nvme(&log), Some(Health { errors: 2, ..good }));
        // Each of these alone means that it is failing, except for the temperature.
        for (bit, is_failing, is_too_hot) in [(0, true, false), (1, false, true), (2, true, false), (3, true, false), (4, true, false), (5, false, false)] {
            log[0] = 1 << bit;
            let h = of_nvme(&log).unwrap();
            assert_eq!((h.is_failing, h.is_too_hot, h.is_bad()), (is_failing, is_too_hot, is_failing), "bit {bit}");
        }
        // Counters have 128 bits.
        log[128 + 15] = 1;
        assert_eq!(of_nvme(&log).unwrap().hours, Some(u64::MAX));
    }
}
