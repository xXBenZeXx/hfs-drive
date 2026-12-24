//! Blocks with metadata. Most of them carry a checksum, which is verified on first use.

use crate::bytes::*;
use crate::crypt::{Cipher, UNIT};
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::ops::Deref;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Neighbours are often needed next, so blocks are read in pieces of this size.
const PIECE: u64 = 64 * 1024;
/// Marks the numbers of blocks that are kept one by one.
const SINGLE: u64 = 1 << 63;
/// Bytes that stay in memory for sure. It can be twice as much.
pub(super) const MEMORY: usize = 16 * 1024 * 1024;

/// Objects start with their checksum, their number, the number of their last change and their type.
pub const HEADER: usize = 32;

/// Types of objects.
pub mod kind {
    pub const CONTAINER: u16 = 0x1;
    pub const TREE: u16 = 0x2;
    pub const TREE_NODE: u16 = 0x3;
    pub const SPACE_MANAGER: u16 = 0x5;
    pub const OBJECT_MAP: u16 = 0xB;
    pub const CHECKPOINT_MAP: u16 = 0xC;
    pub const VOLUME: u16 = 0xD;
}

/// Fletcher's checksum with 64 bits, over everything behind the checksum itself.
pub fn checksum(object: &[u8]) -> u64 {
    const M: u64 = 0xFFFF_FFFF;
    let (mut a, mut b) = (0u64, 0u64);
    // The sums cannot get too large within such a part.
    for part in object[8..].chunks(16 * 1024) {
        for word in part.chunks_exact(4) {
            a += u64::from(le32(word, 0));
            b += a;
        }
        (a, b) = (a % M, b % M);
    }
    let low = M - (a + b) % M;
    let high = M - (a + low) % M;
    high << 32 | low
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Remembers what was used lately. As soon as the younger half is full, the older one is dropped.
pub(super) struct Recent<V, K = u64> {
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
    pub fn put(&mut self, key: K, value: V, weight: usize) {
        if self.weight + weight > self.limit {
            self.old = std::mem::take(&mut self.young);
            self.weight = 0;
        }
        self.weight += weight;
        self.young.insert(key, (value, weight));
    }
}

struct Piece {
    data: Vec<u8>,
    /// One bit for every block whose checksum was correct.
    checked: AtomicU32,
}

/// One block. It stays in memory for as long as somebody uses it.
#[derive(Clone)]
pub struct Block {
    piece: Arc<Piece>,
    nth: usize,
    size: usize,
}

impl Deref for Block {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.piece.data[self.nth * self.size..][..self.size]
    }
}

impl Block {
    fn new(data: Vec<u8>, nth: u64, size: u32) -> Block {
        Block { piece: Arc::new(Piece { data, checked: AtomicU32::new(0) }), nth: nth as usize, size: size as usize }
    }
    pub fn is_intact(&self) -> bool {
        let bit = 1 << self.nth;
        if self.piece.checked.load(Ordering::Relaxed) & bit != 0 {
            return true;
        }
        let intact = le64(self, 0) == checksum(self);
        if intact {
            self.piece.checked.fetch_or(bit, Ordering::Relaxed);
        }
        intact
    }
    /// Number of the object.
    pub fn oid(&self) -> u64 {
        le64(self, 8)
    }
    /// Number of the change that wrote it.
    pub fn xid(&self) -> u64 {
        le64(self, 16)
    }
    pub fn kind(&self) -> u16 {
        le16(self, 24)
    }
}

/// All blocks of a container.
pub struct Blocks {
    dev: Arc<dyn BlockDevice>,
    size: u32,
    count: u64,
    recent: Mutex<Recent<Arc<Piece>>>,
    /// Pieces with bad spots. Trying to read them again can take many seconds.
    bad: Mutex<HashSet<u64>>,
}

impl Blocks {
    /// The size of a block has to be a power of two between 4 KB and 64 KB.
    pub fn new(dev: Arc<dyn BlockDevice>, size: u32) -> Blocks {
        let count = dev.size() / u64::from(size);
        Blocks { dev, size, count, recent: Mutex::new(Recent::new(MEMORY)), bad: Mutex::default() }
    }
    /// Size of a block in bytes.
    pub fn size(&self) -> u32 {
        self.size
    }
    /// Number of blocks on the device. The container can be smaller.
    pub fn count(&self) -> u64 {
        self.count
    }
    pub fn device(&self) -> &dyn BlockDevice {
        &*self.dev
    }

    /// A block as it is, for blocks without a checksum.
    pub fn raw(&self, no: u64) -> Result<Block> {
        if no >= self.count {
            return Err(Error::Corrupt(format!("block {no} does not exist")));
        }
        let (size, bytes) = (self.size as usize, u64::from(self.size));
        let per_piece = PIECE / bytes;
        let (piece, nth) = (no / per_piece, no % per_piece);
        if let Some(piece) = lock(&self.recent).get(piece) {
            return Ok(Block { piece, nth: nth as usize, size });
        }
        if !lock(&self.bad).contains(&piece) {
            let start = piece * PIECE;
            let mut data = vec![0u8; PIECE.min(self.count * bytes - start) as usize];
            if self.dev.read_at(start, &mut data).is_ok() {
                return Ok(self.keep(piece, Block::new(data, nth, self.size)));
            }
            lock(&self.bad).insert(piece);
        }
        // Bad spots on the disk must only matter to those who need them.
        if let Some(piece) = lock(&self.recent).get(SINGLE | no) {
            return Ok(Block { piece, nth: 0, size });
        }
        let mut data = vec![0u8; size];
        self.dev.read_at(no * bytes, &mut data)?;
        Ok(self.keep(SINGLE | no, Block::new(data, 0, self.size)))
    }

    fn keep(&self, key: u64, block: Block) -> Block {
        lock(&self.recent).put(key, block.piece.clone(), block.piece.data.len());
        block
    }

    /// A block of an encrypted volume.
    pub(super) fn decrypted(&self, no: u64, cipher: &Cipher) -> Result<Block> {
        let mut data = self.raw(no)?.to_vec();
        cipher.decrypt(no * (data.len() / UNIT) as u64, &mut data);
        Ok(Block::new(data, 0, self.size))
    }

    /// The object with a certain number, which should be in this block.
    pub fn object(&self, no: u64, oid: u64) -> Result<Block> {
        Self::verified(self.raw(no)?, no, oid)
    }

    pub(super) fn verified(b: Block, no: u64, oid: u64) -> Result<Block> {
        if !b.is_intact() {
            return Err(Error::Corrupt(format!("wrong checksum in block {no}")));
        }
        if b.oid() != oid {
            return Err(Error::Corrupt(format!("block {no} holds object {} instead of {oid}", b.oid())));
        }
        Ok(b)
    }

    /// An object that is addressed by its position.
    pub fn at(&self, no: u64, kind: u16) -> Result<Block> {
        let b = self.object(no, no)?;
        if b.kind() != kind {
            return Err(Error::Corrupt(format!("block {no} has type {:#x} instead of {kind:#x}", b.kind())));
        }
        Ok(b)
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
    }

    #[test]
    fn a_checksum_covers_everything() {
        let mut block = vec![0u8; 65536];
        for (i, b) in block.iter_mut().enumerate() {
            *b = (i * 7 % 251) as u8;
        }
        let sum = checksum(&block);
        block[..8].fill(0xAA);
        assert_eq!(checksum(&block), sum);
        for at in [8, 4095, 65535] {
            block[at] ^= 1;
            assert_ne!(checksum(&block), sum);
            block[at] ^= 1;
        }
        // Large values must not run over.
        block.fill(0xFE);
        assert_eq!(checksum(&block[..4096]) & 0xFFFF_FFFF, {
            let (mut a, mut b) = (0u64, 0u64);
            for _ in 0..1022 {
                a = (a + 0xFEFE_FEFE) % 0xFFFF_FFFF;
                b = (b + a) % 0xFFFF_FFFF;
            }
            0xFFFF_FFFF - (a + b) % 0xFFFF_FFFF
        });
    }
}
