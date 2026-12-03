//! The write-ahead log's record format.
//!
//! A transaction is a set of drive writes that must all happen or none.
//! Its record is one header block, naming each write's drive, offset and
//! length, followed by the bytes to write. Replaying a record does the
//! writes again, which is harmless however often it is done.
//!
//! A transaction may also carry intents: stripes about to be overwritten
//! whole, in place, without their data going through the log. An intent
//! says only that the stripe may be found half written. Replay settles
//! such a stripe: it takes the data on the drives as it is and writes
//! parity and checksums to match.
//!
//! The log area starts with a super block that says which sequence
//! number the first record after it must carry. Records follow one
//! another from block 1; the first block that is not the next record in
//! sequence, with both checksums good, is the end of the log.

use crate::alloc::{ChunkId, DriveId};
use crate::crc::crc32c;
use crate::layout::BLOCK;

const B: usize = BLOCK as usize;
const MAGIC_RECORD: u64 = 0x3147_4f4c_5258_494d; // "MIXRLOG1"
const MAGIC_SUPER: u64 = 0x3150_5553_5258_494d; // "MIXRSUP1"
const EXTENTS_AT: usize = 40;
const EXTENT: usize = 16;
/// Writes one transaction may hold: what fits the header block.
pub const MAX_EXTENTS: usize = (B - 4 - EXTENTS_AT) / EXTENT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    pub drive: DriveId,
    pub off: u64,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Txn {
    pub extents: Vec<Extent>,
    /// Stripes being overwritten whole, in place.
    pub intents: Vec<(ChunkId, u64)>,
}

fn seal(block: &mut [u8]) {
    let crc = crc32c(&block[..B - 4]);
    block[B - 4..].copy_from_slice(&crc.to_le_bytes());
}

fn sealed(block: &[u8]) -> bool {
    block.len() == B && block[B - 4..] == crc32c(&block[..B - 4]).to_le_bytes()
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

impl Txn {
    pub fn put(&mut self, drive: DriveId, off: u64, data: &[u8]) {
        debug_assert!(off.is_multiple_of(BLOCK) && data.len().is_multiple_of(B));
        self.extents.push(Extent { drive, off, data: data.to_vec() });
    }

    pub fn intent(&mut self, chunk: ChunkId, stripe: u64) {
        self.intents.push((chunk, stripe));
    }

    /// Entries in the header block: writes and intents.
    pub fn len(&self) -> usize {
        self.extents.len() + self.intents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The record: a header block and the payload.
    pub fn encode(&self, seq: u64, pool: u64) -> Vec<u8> {
        assert!(self.len() <= MAX_EXTENTS);
        let payload: usize = self.extents.iter().map(|e| e.data.len()).sum();
        let mut rec = vec![0u8; B + payload];
        let (head, body) = rec.split_at_mut(B);
        let mut at = 0;
        for (i, e) in self.extents.iter().enumerate() {
            body[at..at + e.data.len()].copy_from_slice(&e.data);
            at += e.data.len();
            let x = &mut head[EXTENTS_AT + i * EXTENT..][..EXTENT];
            x[0..2].copy_from_slice(&e.drive.to_le_bytes());
            x[4..8].copy_from_slice(&((e.data.len() / B) as u32).to_le_bytes());
            x[8..16].copy_from_slice(&e.off.to_le_bytes());
        }
        for (i, (chunk, stripe)) in self.intents.iter().enumerate() {
            let x = &mut head[EXTENTS_AT + (self.extents.len() + i) * EXTENT..][..EXTENT];
            x[0..4].copy_from_slice(&chunk.to_le_bytes());
            x[8..16].copy_from_slice(&stripe.to_le_bytes());
        }
        head[28..32].copy_from_slice(&(self.intents.len() as u32).to_le_bytes());
        head[0..8].copy_from_slice(&MAGIC_RECORD.to_le_bytes());
        head[8..16].copy_from_slice(&seq.to_le_bytes());
        head[16..20].copy_from_slice(&(self.extents.len() as u32).to_le_bytes());
        head[20..24].copy_from_slice(&((payload / B) as u32).to_le_bytes());
        head[24..28].copy_from_slice(&crc32c(body).to_le_bytes());
        head[32..40].copy_from_slice(&pool.to_le_bytes());
        seal(head);
        rec
    }
}

/// A record's header block, checked.
#[derive(Debug)]
pub struct Header {
    pub seq: u64,
    pub payload_blocks: u32,
    payload_crc: u32,
    /// Drive, offset and length in blocks of each write.
    extents: Vec<(DriveId, u64, u32)>,
    intents: Vec<(ChunkId, u64)>,
}

/// A header block of pool `pool`'s log; blocks an older pool left on
/// the drive are not.
pub fn parse_header(block: &[u8], pool: u64) -> Option<Header> {
    if !sealed(block) || u64_at(block, 0) != MAGIC_RECORD || u64_at(block, 32) != pool {
        return None;
    }
    let n = u32_at(block, 16) as usize;
    let n_intents = u32_at(block, 28) as usize;
    if n + n_intents > MAX_EXTENTS {
        return None;
    }
    let intents = (0..n_intents)
        .map(|i| {
            let x = &block[EXTENTS_AT + (n + i) * EXTENT..][..EXTENT];
            (u32_at(x, 0), u64_at(x, 8))
        })
        .collect();
    let extents: Vec<(DriveId, u64, u32)> = (0..n)
        .map(|i| {
            let x = &block[EXTENTS_AT + i * EXTENT..][..EXTENT];
            (u16::from_le_bytes([x[0], x[1]]), u64_at(x, 8), u32_at(x, 4))
        })
        .collect();
    let payload_blocks = u32_at(block, 20);
    let total: u64 = extents.iter().map(|e| e.2 as u64).sum();
    (total == payload_blocks as u64).then_some(Header {
        seq: u64_at(block, 8),
        payload_blocks,
        payload_crc: u32_at(block, 24),
        extents,
        intents,
    })
}

impl Header {
    /// The transaction, if the payload is the one the header describes.
    pub fn decode(&self, payload: &[u8]) -> Option<Txn> {
        if payload.len() != self.payload_blocks as usize * B || crc32c(payload) != self.payload_crc
        {
            return None;
        }
        let mut txn = Txn { extents: Vec::new(), intents: self.intents.clone() };
        let mut at = 0;
        for &(drive, off, blocks) in &self.extents {
            let len = blocks as usize * B;
            txn.extents.push(Extent { drive, off, data: payload[at..at + len].to_vec() });
            at += len;
        }
        Some(txn)
    }
}

/// The log's super block: the sequence number of the record at block 1.
pub fn encode_super(tail_seq: u64, pool: u64) -> Vec<u8> {
    let mut b = vec![0u8; B];
    b[0..8].copy_from_slice(&MAGIC_SUPER.to_le_bytes());
    b[8..16].copy_from_slice(&tail_seq.to_le_bytes());
    b[16..24].copy_from_slice(&pool.to_le_bytes());
    seal(&mut b);
    b
}

pub fn parse_super(block: &[u8], pool: u64) -> Option<u64> {
    (sealed(block) && u64_at(block, 0) == MAGIC_SUPER && u64_at(block, 16) == pool)
        .then(|| u64_at(block, 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Txn {
        let mut t = Txn::default();
        t.put(3, 8192, &[7u8; 2 * B]);
        t.put(0, 1 << 40, &[9u8; B]);
        t.intent(7, 123_456);
        t.intent(2, 0);
        t
    }

    #[test]
    fn round_trip() {
        let t = sample();
        let rec = t.encode(42, 5);
        assert_eq!(rec.len(), 4 * B);
        assert!(parse_header(&rec[..B], 6).is_none(), "another pool's record");
        let h = parse_header(&rec[..B], 5).unwrap();
        assert_eq!((h.seq, h.payload_blocks), (42, 3));
        assert_eq!(h.decode(&rec[B..]).unwrap(), t);
    }

    #[test]
    fn damage_is_noticed() {
        let rec = sample().encode(1, 5);
        for at in [0, 9, 17, 21, 25, 33, 48, B - 1] {
            let mut bad = rec.clone();
            bad[at] ^= 1;
            assert!(parse_header(&bad[..B], 5).is_none(), "header byte {at}");
        }
        let h = parse_header(&rec[..B], 5).unwrap();
        let mut body = rec[B..].to_vec();
        body[B + 5] ^= 1;
        assert!(h.decode(&body).is_none());
        assert!(h.decode(&body[..B]).is_none());
        // Zeros and a super block are not records.
        assert!(parse_header(&[0u8; B], 5).is_none());
        assert!(parse_header(&encode_super(1, 5), 5).is_none());
    }

    #[test]
    fn super_block() {
        let s = encode_super(77, 5);
        assert_eq!(parse_super(&s, 5), Some(77));
        assert_eq!(parse_super(&s, 6), None);
        let mut bad = s.clone();
        bad[8] ^= 1;
        assert_eq!(parse_super(&bad, 5), None);
        assert_eq!(parse_super(&[0u8; B], 5), None);
        assert_eq!(parse_super(&sample().encode(1, 5)[..B], 5), None);
    }
}
