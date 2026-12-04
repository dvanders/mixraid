//! Where things are: device address -> chunk -> stripe -> slab offset.

use crate::alloc::{Chunk, ChunkId, ChunkKind, Pool, SlabRef};
use crate::layout::{
    slab_payload, BLOCK, CSUM, CSUM_AREA, CSUM_COPIES, CSUM_REGION, RESERVED_HEAD, SLAB,
    SLAB_HEADER, STRIPE_UNIT,
};

pub const BLOCKS_PER_UNIT: usize = (STRIPE_UNIT / BLOCK) as usize;
/// Stripes whose checksums share one block of a checksum area.
const STRIPES_PER_CSUM_BLOCK: u64 = BLOCK / (BLOCKS_PER_UNIT as u64 * CSUM);

/// The shape of a data chunk.
///
/// A stripe has `width` slots: the data units in order, then P, then Q.
/// Slot `j` of stripe `s` lives on member `(s + j) % width`, so parity
/// moves one member along with each stripe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub width: usize,
    pub parity: usize,
}

impl Shape {
    /// `None` for a log chunk.
    pub fn of(c: &Chunk) -> Option<Shape> {
        match c.kind {
            ChunkKind::Parity { parity } => {
                Some(Shape { width: c.width(), parity: parity as usize })
            }
            ChunkKind::Log | ChunkKind::Free => None,
        }
    }

    pub fn data(&self) -> usize {
        self.width - self.parity
    }

    /// Device bytes in one stripe.
    pub fn stripe_bytes(&self) -> u64 {
        self.data() as u64 * STRIPE_UNIT
    }

    pub fn member(&self, stripe: u64, slot: usize) -> usize {
        ((stripe % self.width as u64) as usize + slot) % self.width
    }

    pub fn slot(&self, stripe: u64, member: usize) -> usize {
        (member + self.width - (stripe % self.width as u64) as usize) % self.width
    }

    /// Copies kept of each member's checksums: on the member itself and
    /// on the members before it, each on a different drive.
    pub fn csum_copies(&self) -> usize {
        self.width.min(CSUM_COPIES as usize)
    }

    /// The member whose slab holds copy `copy` of `member`'s checksums.
    /// Copy 0 is the member's own.
    pub fn csum_holder(&self, member: usize, copy: usize) -> usize {
        (member + self.width - copy) % self.width
    }
}

/// Drive offset of a slab.
pub fn slab_offset(m: SlabRef) -> u64 {
    RESERVED_HEAD + m.slab as u64 * SLAB
}

/// Drive offset of the written-stripe bitmap block in a slab's header.
pub fn bitmap_offset(m: SlabRef) -> u64 {
    slab_offset(m) + BLOCK
}

/// Drive offset of a member's unit of a stripe.
pub fn unit_offset(m: SlabRef, stripe: u64) -> u64 {
    slab_offset(m) + SLAB_HEADER + CSUM_REGION + stripe * STRIPE_UNIT
}

/// Where a unit's checksums are in checksum area `copy` of slab
/// `holder`: the drive offset of the block, and the byte range in it.
pub fn csum_place(holder: SlabRef, copy: usize, stripe: u64) -> (u64, std::ops::Range<usize>) {
    let block = stripe / STRIPES_PER_CSUM_BLOCK;
    let at = (stripe % STRIPES_PER_CSUM_BLOCK) as usize * BLOCKS_PER_UNIT * CSUM as usize;
    let off = slab_offset(holder) + SLAB_HEADER + copy as u64 * CSUM_AREA + block * BLOCK;
    (off, at..at + BLOCKS_PER_UNIT * CSUM as usize)
}

/// The block device's address space: the pieces of the pool's table,
/// end to end, neighbours in device and chunk joined into extents.
#[derive(Clone, Debug, Default)]
pub struct AddrMap {
    /// End address of each extent, ascending.
    ends: Vec<u64>,
    /// Its chunk, and where in the chunk it starts.
    at: Vec<(ChunkId, u64)>,
}

impl AddrMap {
    pub fn new(pool: &Pool) -> AddrMap {
        let mut map = AddrMap::default();
        let mut last: Option<(ChunkId, u16)> = None;
        for &(id, piece) in &pool.table {
            match (last, map.ends.last_mut()) {
                (Some((c, p)), Some(end)) if c == id && p + 1 == piece => *end += slab_payload(),
                _ => {
                    map.ends.push(map.size() + slab_payload());
                    map.at.push((id, piece as u64 * slab_payload()));
                }
            }
            last = Some((id, piece));
        }
        map
    }

    pub fn size(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    /// The chunk holding address `off`, the offset within it, and how
    /// many bytes from there on are neighbours in the chunk too.
    pub fn locate(&self, off: u64) -> Option<(ChunkId, u64, u64)> {
        let i = self.ends.partition_point(|&e| e <= off);
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        self.at.get(i).map(|&(id, at)| (id, at + off - start, self.ends[i] - off))
    }

    /// How many extents there are.
    pub fn extents(&self) -> usize {
        self.ends.len()
    }

    pub fn start_of(&self, n: usize) -> u64 {
        if n == 0 {
            0
        } else {
            self.ends[n - 1]
        }
    }
}

const _: () = assert!(slab_payload().is_multiple_of(STRIPE_UNIT));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::Policy;
    use crate::layout::{units_per_slab, RESERVED_TAIL};

    #[test]
    fn slots_and_members_are_a_rotation() {
        for width in 2..=9 {
            for parity in 1..=2usize.min(width - 1) {
                let sh = Shape { width, parity };
                let mut p_on = vec![0; width];
                for s in 0..width as u64 * 3 {
                    let mut seen = vec![false; width];
                    for slot in 0..width {
                        let m = sh.member(s, slot);
                        assert!(!seen[m]);
                        seen[m] = true;
                        assert_eq!(sh.slot(s, m), slot);
                    }
                    p_on[sh.member(s, sh.data())] += 1;
                }
                assert!(p_on.iter().all(|&n| n == 3), "parity is spread evenly");
            }
        }
    }

    #[test]
    fn checksum_copies_are_on_different_members() {
        for width in 2..=9 {
            let sh = Shape { width, parity: 1 };
            for m in 0..width {
                let holders: std::collections::HashSet<_> =
                    (0..sh.csum_copies()).map(|c| sh.csum_holder(m, c)).collect();
                assert_eq!(holders.len(), sh.csum_copies());
                assert_eq!(sh.csum_holder(m, 0), m);
            }
        }
    }

    #[test]
    fn offsets_stay_inside_the_slab() {
        let m = SlabRef { drive: 0, slab: 3 };
        let base = RESERVED_HEAD + 3 * SLAB;
        let last = units_per_slab() - 1;
        assert_eq!(unit_offset(m, 0), base + SLAB_HEADER + CSUM_REGION);
        assert!(bitmap_offset(m) + BLOCK <= base + SLAB_HEADER);
        assert_eq!(unit_offset(m, last) + STRIPE_UNIT, base + SLAB);
        let (off, range) = csum_place(m, 2, last);
        assert!(off + BLOCK <= base + SLAB_HEADER + CSUM_REGION);
        assert!(off >= base + SLAB_HEADER + 2 * CSUM_AREA);
        assert!(range.end <= BLOCK as usize);
        // Neighbouring stripes do not share checksum bytes.
        let (o0, r0) = csum_place(m, 0, 63);
        let (o1, r1) = csum_place(m, 0, 64);
        assert_eq!(r0.end, BLOCK as usize);
        assert_eq!((o1, r1.start), (o0 + BLOCK, 0));
    }

    #[test]
    fn address_map_covers_the_device() {
        let d = |n: u64| n * SLAB + RESERVED_HEAD + RESERVED_TAIL;
        let mut pool = Pool::new(Policy::default(), &[d(3), d(3), d(3), d(2)]).unwrap();
        pool.alloc_log(1).unwrap();
        pool.fill();
        let map = AddrMap::new(&pool);
        assert_eq!(map.size(), pool.data_bytes());
        let mut off = 0;
        for c in pool.chunks.iter().filter(|c| Shape::of(c).is_some()) {
            assert_eq!(map.locate(off), Some((c.id, 0, c.data_bytes())));
            off += c.data_bytes();
            assert_eq!(map.locate(off - 1), Some((c.id, c.data_bytes() - 1, 1)));
        }
        assert_eq!(map.locate(off), None);
    }
}
