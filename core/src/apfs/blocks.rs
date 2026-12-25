//! Blocks with metadata. Most of them carry a checksum, which is verified on first use.
//!
//! A changed block waits here until the next checkpoint, and everybody already sees it.

use crate::bytes::*;
use crate::crypt::{Cipher, UNIT};
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::recent::Recent;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    /// Lists of the lists below, for very large containers.
    pub const CHUNK_GROUPS: u16 = 0x6;
    /// Tells how much of each part of the container is free.
    pub const CHUNKS: u16 = 0x7;
    pub const OBJECT_MAP: u16 = 0xB;
    pub const CHECKPOINT_MAP: u16 = 0xC;
    pub const VOLUME: u16 = 0xD;
    pub const REAPER: u16 = 0x11;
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
    /// A block from this program itself. Its checksum is only calculated when it goes to the disk.
    pub(super) fn own(data: Vec<u8>) -> Block {
        let size = data.len();
        Block { piece: Arc::new(Piece { data, checked: AtomicU32::new(1) }), nth: 0, size }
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
    /// Blocks that were changed and are not on the disk yet.
    waiting: Mutex<HashMap<u64, Block>>,
    /// Blocks were written, so there may be single ones that are newer than their pieces.
    written: AtomicBool,
}

impl Blocks {
    /// The size of a block has to be a power of two between 4 KB and 64 KB.
    pub fn new(dev: Arc<dyn BlockDevice>, size: u32) -> Blocks {
        let count = dev.size() / u64::from(size);
        Blocks {
            dev,
            size,
            count,
            recent: Mutex::new(Recent::new(MEMORY)),
            bad: Mutex::default(),
            waiting: Mutex::default(),
            written: AtomicBool::new(false),
        }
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
        if self.written.load(Ordering::Relaxed) {
            if let Some(b) = lock(&self.waiting).get(&no) {
                return Ok(b.clone());
            }
            if let Some(piece) = lock(&self.recent).get(SINGLE | no) {
                return Ok(Block { piece, nth: 0, size });
            }
        }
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

    /// Changes a block. It goes to the disk with the next checkpoint. Returns what was waiting before.
    pub(super) fn put(&self, no: u64, block: Block) -> Option<Block> {
        self.written.store(true, Ordering::Relaxed);
        lock(&self.waiting).insert(no, block)
    }

    /// Takes back a change.
    pub(super) fn take_back(&self, no: u64, before: Option<Block>) {
        let mut waiting = lock(&self.waiting);
        match before {
            Some(b) => _ = waiting.insert(no, b),
            None => _ = waiting.remove(&no),
        }
    }

    /// Everything that waits for the next checkpoint. It stays here until it is on the disk, because the
    /// checkpoint can fail.
    pub(super) fn all_waiting(&self) -> Vec<(u64, Block)> {
        lock(&self.waiting).iter().map(|(no, b)| (*no, b.clone())).collect()
    }

    /// How many blocks wait for the next checkpoint.
    pub(super) fn waiting(&self) -> usize {
        lock(&self.waiting).len()
    }

    /// These blocks are not in use any more, so nothing has to be written to them.
    pub(super) fn forget_waiting(&self, start: u64, end: u64) {
        let mut waiting = lock(&self.waiting);
        if end - start > waiting.len() as u64 {
            waiting.retain(|no, _| !(start..end).contains(no));
        } else {
            (start..end).for_each(|no| _ = waiting.remove(&no));
        }
    }

    /// The block is on the disk now. What was read before is outdated.
    pub(super) fn has_written(&self, no: u64, block: Block) {
        self.written.store(true, Ordering::Relaxed);
        lock(&self.waiting).remove(&no);
        let mut recent = lock(&self.recent);
        recent.remove(no / (PIECE / u64::from(self.size)));
        recent.put(SINGLE | no, block.piece, self.size as usize);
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
