//! What a drive says about itself and its pool.
//!
//! Block 0 of every drive, and again its last block, is the superblock:
//! which pool the drive belongs to and which of its drives it is. The
//! pool map (the drives, their states, and every chunk's slabs) follows
//! in two areas of the reserved head. The map is the same bytes on every
//! drive. A new generation goes to the area the last one did not use,
//! on every drive, before anything depends on it; the newest whole copy
//! found on any drive is the pool's map.

use crate::alloc::{ChunkKind, DriveState, Policy, Pool, SlabRef};
use crate::crc::crc32c;
use crate::layout::{BLOCK, RESERVED_HEAD};

const B: usize = BLOCK as usize;
const MAGIC_SUPER: u64 = 0x3142_5553_5258_494d; // "MIXRSUB1"
const MAGIC_MAP: u64 = 0x3150_414d_5258_494d; // "MIXRMAP1"

/// Format features a pool may use that an older mixraid must not
/// touch. They are bits in every superblock and map header; a pool
/// with a bit this build does not know is refused, unharmed. None yet.
pub const KNOWN_INCOMPAT: u64 = INCOMPAT_TABLE | INCOMPAT_REMOVED | INCOMPAT_CLASSES;
/// The map says of each drive whether it is fast.
pub const INCOMPAT_CLASSES: u64 = 4;
/// A drive of the pool has been taken out of it.
pub const INCOMPAT_REMOVED: u64 = 2;
/// The pool map carries a table of the block device's pieces, and may
/// have chunks that were given up.
pub const INCOMPAT_TABLE: u64 = 1;
/// The features this build gives the pools it writes.
const INCOMPAT: u64 = 0;

/// Where the two map areas start on a drive, and how big one may be.
pub const MAP_AREAS: [u64; 2] = [1 << 20, 32 << 20];
pub const MAP_AREA_BYTES: u64 = 31 << 20;
const _: () = assert!(MAP_AREAS[1] + MAP_AREA_BYTES <= RESERVED_HEAD);

/// The map area generation `g` is written to.
pub fn map_area(generation: u64) -> u64 {
    MAP_AREAS[(generation % 2) as usize]
}

/// Where the second superblock is on a drive of `bytes`.
pub fn tail_super(bytes: u64) -> u64 {
    (bytes / BLOCK - 1) * BLOCK
}

fn seal(block: &mut [u8]) {
    let crc = crc32c(&block[..B - 4]);
    block[B - 4..].copy_from_slice(&crc.to_le_bytes());
}

fn sealed(block: &[u8]) -> bool {
    block.len() == B && block[B - 4..] == crc32c(&block[..B - 4]).to_le_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub pool: u64,
    pub uuid: u64,
    pub index: u16,
}

impl Superblock {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; B];
        b[0..8].copy_from_slice(&MAGIC_SUPER.to_le_bytes());
        b[8..16].copy_from_slice(&self.pool.to_le_bytes());
        b[16..24].copy_from_slice(&self.uuid.to_le_bytes());
        b[24..26].copy_from_slice(&self.index.to_le_bytes());
        b[32..40].copy_from_slice(&INCOMPAT.to_le_bytes());
        seal(&mut b);
        b
    }

    pub fn parse(b: &[u8]) -> Option<Superblock> {
        let mut r = Reader { b, at: 0 };
        (sealed(b) && r.u64()? == MAGIC_SUPER)
            .then(|| Some(Superblock { pool: r.u64()?, uuid: r.u64()?, index: r.u16()? }))?
    }
}

/// Whether `b` is a superblock or a map header of a format this build
/// does not know.
pub fn too_new(b: &[u8]) -> bool {
    let magic = b.get(0..8).map(|m| u64::from_le_bytes(m.try_into().unwrap()));
    let at = match magic {
        Some(MAGIC_SUPER) => 32,
        Some(MAGIC_MAP) => 32,
        _ => return false,
    };
    sealed(b) && u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) & !KNOWN_INCOMPAT != 0
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.at..self.at + n)?;
        self.at += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

/// The pool map as it goes to disk: a header block, then the body
/// padded to whole blocks.
pub fn encode_map(pool: &Pool) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(pool.policy.parity);
    body.extend((pool.policy.max_width as u16).to_le_bytes());
    body.extend((pool.drives.len() as u16).to_le_bytes());
    for d in &pool.drives {
        body.extend(d.uuid.to_le_bytes());
        body.extend(d.bytes.to_le_bytes());
        body.push(d.state as u8);
    }
    body.extend((pool.chunks.len() as u32).to_le_bytes());
    for c in &pool.chunks {
        body.push(match c.kind {
            ChunkKind::Log => 0,
            ChunkKind::Parity { parity } => parity,
            ChunkKind::Free => 255,
        });
        body.extend((c.members.len() as u16).to_le_bytes());
        for m in &c.members {
            body.extend(m.drive.to_le_bytes());
            body.extend(m.slab.to_le_bytes());
        }
    }
    // A pool that was never repacked is written as it always was, for
    // older versions to read.
    let mut incompat = INCOMPAT;
    if pool.drives.iter().any(|d| d.state == DriveState::Removed) {
        incompat |= INCOMPAT_REMOVED;
    }
    if !pool.is_plain() {
        incompat |= INCOMPAT_TABLE;
        body.extend((pool.table.len() as u32).to_le_bytes());
        for &(chunk, piece) in &pool.table {
            body.extend(chunk.to_le_bytes());
            body.extend(piece.to_le_bytes());
        }
    }
    // Last, and only if any drive is fast: a byte for each.
    if pool.drives.iter().any(|d| d.fast) {
        incompat |= INCOMPAT_CLASSES;
        body.extend(pool.drives.iter().map(|d| d.fast as u8));
    }
    let len = body.len();
    body.resize(len.div_ceil(B) * B, 0);

    let mut out = vec![0u8; B];
    out[0..8].copy_from_slice(&MAGIC_MAP.to_le_bytes());
    out[8..16].copy_from_slice(&pool.id.to_le_bytes());
    out[16..24].copy_from_slice(&pool.generation.to_le_bytes());
    out[24..28].copy_from_slice(&(len as u32).to_le_bytes());
    out[28..32].copy_from_slice(&crc32c(&body).to_le_bytes());
    out[32..40].copy_from_slice(&incompat.to_le_bytes());
    seal(&mut out);
    out.extend(body);
    assert!(out.len() as u64 <= MAP_AREA_BYTES, "the pool map has outgrown its area");
    out
}

/// A map's header block, checked.
#[derive(Clone, Copy, Debug)]
pub struct MapHeader {
    pub pool: u64,
    pub generation: u64,
    len: u32,
    crc: u32,
    incompat: u64,
}

impl MapHeader {
    pub fn parse(b: &[u8]) -> Option<MapHeader> {
        let mut r = Reader { b, at: 0 };
        if !sealed(b) || r.u64()? != MAGIC_MAP {
            return None;
        }
        let h = MapHeader {
            pool: r.u64()?,
            generation: r.u64()?,
            len: r.u32()?,
            crc: r.u32()?,
            incompat: r.u64()?,
        };
        (h.body_bytes() as u64 + BLOCK <= MAP_AREA_BYTES).then_some(h)
    }

    /// Bytes of body to read after the header block.
    pub fn body_bytes(&self) -> usize {
        (self.len as usize).div_ceil(B) * B
    }

    /// The pool, if the body is the one the header describes and makes
    /// sense.
    pub fn decode(&self, body: &[u8]) -> Option<Pool> {
        if body.len() != self.body_bytes() || crc32c(body) != self.crc {
            return None;
        }
        let mut r = Reader { b: &body[..self.len as usize], at: 0 };
        let policy = Policy { parity: r.u8()?, max_width: r.u16()? as usize };
        let mut drives = Vec::new();
        for _ in 0..r.u16()? {
            drives.push((r.u64()?, r.u64()?, DriveState::from_u8(r.u8()?)?, false));
        }
        let mut chunks = Vec::new();
        for _ in 0..r.u32()? {
            let kind = match r.u8()? {
                0 => ChunkKind::Log,
                parity @ 1..=2 => ChunkKind::Parity { parity },
                255 => ChunkKind::Free,
                _ => return None,
            };
            let mut members = Vec::new();
            for _ in 0..r.u16()? {
                members.push(SlabRef { drive: r.u16()?, slab: r.u32()? });
            }
            chunks.push((kind, members));
        }
        let table = if self.incompat & INCOMPAT_TABLE != 0 {
            let mut table = Vec::new();
            for _ in 0..r.u32()? {
                table.push((r.u32()?, r.u16()?));
            }
            Some(table)
        } else {
            None
        };
        if self.incompat & INCOMPAT_CLASSES != 0 {
            for d in &mut drives {
                d.3 = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
            }
        }
        Pool::from_parts(policy, self.pool, self.generation, drives, chunks, table).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{RESERVED_TAIL, SLAB};

    fn pool() -> Pool {
        let d = |n: u64| n * SLAB + RESERVED_HEAD + RESERVED_TAIL;
        let mut pool =
            Pool::new(Policy::default(), &[d(6), d(6), d(6), d(4), d(2)]).unwrap().with_id(0xfeed);
        pool.alloc_log(1).unwrap();
        pool.fill();
        pool.drives[3].state = DriveState::Rebuilding;
        pool.drives[4].state = DriveState::Missing;
        pool.generation = 9;
        pool
    }

    #[test]
    fn superblock_round_trip() {
        let sb = Superblock { pool: 7, uuid: 0x1234_5678_9abc, index: 3 };
        let b = sb.encode();
        assert_eq!(Superblock::parse(&b), Some(sb));
        let mut bad = b.clone();
        bad[17] ^= 1;
        assert_eq!(Superblock::parse(&bad), None);
        assert_eq!(Superblock::parse(&[0u8; B]), None);
    }

    #[test]
    fn unknown_features_are_noticed() {
        let sb = Superblock { pool: 1, uuid: 2, index: 3 }.encode();
        let map = encode_map(&pool());
        for good in [&sb[..], &map[..B]] {
            assert!(!too_new(good));
            let mut b = good.to_vec();
            b[33] |= 0x80;
            seal(&mut b);
            assert!(too_new(&b));
        }
        assert!(!too_new(&[0u8; B]));
        assert!(!too_new(&[]));
    }

    #[test]
    fn map_round_trip() {
        let pool = pool();
        let bytes = encode_map(&pool);
        assert!(bytes.len().is_multiple_of(B));
        let h = MapHeader::parse(&bytes[..B]).unwrap();
        assert_eq!((h.pool, h.generation), (0xfeed, 9));
        assert_eq!(h.body_bytes(), bytes.len() - B);
        let back = h.decode(&bytes[B..]).unwrap();
        assert_eq!(back.policy, pool.policy);
        assert_eq!((back.id, back.generation), (pool.id, pool.generation));
        assert_eq!(back.chunks.len(), pool.chunks.len());
        for (a, b) in back.chunks.iter().zip(&pool.chunks) {
            assert_eq!((a.id, a.kind, &a.members), (b.id, b.kind, &b.members));
        }
        for (a, b) in back.drives.iter().zip(&pool.drives) {
            assert_eq!((a.uuid, a.bytes, a.state), (b.uuid, b.bytes, b.state));
            assert_eq!(a.free_slabs(), b.free_slabs());
        }
    }

    #[test]
    fn a_repacked_pool_round_trips_and_is_marked() {
        let plain = pool();
        let bytes = encode_map(&plain);
        assert_eq!(bytes[32..40], 0u64.to_le_bytes(), "a plain pool is written as it always was");
        let back = MapHeader::parse(&bytes[..B]).unwrap().decode(&bytes[B..]).unwrap();
        assert_eq!(back.table, plain.table);
        assert!(back.is_plain());

        // The last data chunk given up, and the first two pieces
        // changed over.
        let mut pool = plain.clone();
        let last = pool.chunks.last().unwrap().id;
        pool.table.retain(|e| e.0 != last);
        pool.free_chunk(last).unwrap();
        pool.table.swap(0, 1);
        let bytes = encode_map(&pool);
        assert_eq!(bytes[32..40], INCOMPAT_TABLE.to_le_bytes());
        assert!(!too_new(&bytes[..B]));
        let back = MapHeader::parse(&bytes[..B]).unwrap().decode(&bytes[B..]).unwrap();
        assert_eq!(back.table, pool.table);
        assert_eq!(back.chunks[last as usize].kind, ChunkKind::Free);
        assert_eq!(back.data_bytes(), pool.data_bytes());
        for (a, b) in back.drives.iter().zip(&pool.drives) {
            assert_eq!(a.free_slabs(), b.free_slabs());
        }
        // A table that names a piece twice is not believed.
        pool.table[0] = pool.table[2];
        let bytes = encode_map(&pool);
        assert!(MapHeader::parse(&bytes[..B]).unwrap().decode(&bytes[B..]).is_none());
    }

    #[test]
    fn fast_drives_round_trip_and_are_marked() {
        let mut pool = pool();
        pool.drives[1].fast = true;
        pool.drives[4].fast = true;
        let bytes = encode_map(&pool);
        assert_eq!(bytes[32..40], INCOMPAT_CLASSES.to_le_bytes());
        let back = MapHeader::parse(&bytes[..B]).unwrap().decode(&bytes[B..]).unwrap();
        let fast: Vec<bool> = back.drives.iter().map(|d| d.fast).collect();
        assert_eq!(fast, [false, true, false, false, true]);
        assert_eq!(back.table, pool.table);
    }

    #[test]
    fn a_damaged_map_is_not_a_map() {
        let bytes = encode_map(&pool());
        let h = MapHeader::parse(&bytes[..B]).unwrap();
        let mut body = bytes[B..].to_vec();
        body[10] ^= 1;
        assert!(h.decode(&body).is_none());
        let mut head = bytes[..B].to_vec();
        head[20] ^= 1;
        assert!(MapHeader::parse(&head).is_none());
        assert!(MapHeader::parse(&Superblock { pool: 1, uuid: 2, index: 0 }.encode()).is_none());
    }
}
