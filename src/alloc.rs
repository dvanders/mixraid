//! The slab allocator: which slabs of which drives make up each chunk.
//!
//! A chunk is one slab from each of `width` different drives; `parity` of
//! them hold parity and the rest data. A new chunk takes a slab from the
//! drives with the most free slabs, as many as `max_width` allows, so
//! chunks start wide and narrow as the small drives fill.

use crate::layout;

pub type DriveId = u16;
pub type ChunkId = u32;

/// Copies of every log record, each on a different drive.
pub const LOG_COPIES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlabRef {
    pub drive: DriveId,
    pub slab: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkKind {
    /// Data and parity, `parity` members' worth of the latter.
    Parity { parity: u8 },
    /// The write-ahead log: every member holds the same bytes.
    Log,
    /// A chunk that was given up: no members, and its id to be used
    /// again.
    Free,
}

#[derive(Clone, Debug)]
pub struct Chunk {
    pub id: ChunkId,
    pub kind: ChunkKind,
    pub members: Vec<SlabRef>,
}

impl Chunk {
    pub fn width(&self) -> usize {
        self.members.len()
    }

    /// Bytes of the block device this chunk provides (none for the log).
    pub fn data_bytes(&self) -> u64 {
        match self.kind {
            ChunkKind::Parity { parity } => {
                (self.width() - parity as usize) as u64 * layout::slab_payload()
            }
            ChunkKind::Log | ChunkKind::Free => 0,
        }
    }

    /// Pieces of the block device this chunk can hold, each the
    /// payload of one slab.
    pub fn pieces(&self) -> u16 {
        (self.data_bytes() / layout::slab_payload()) as u16
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveState {
    /// Holds everything it should.
    Ok = 0,
    /// A replacement being filled: written to, not yet read from.
    Rebuilding = 1,
    /// Gone. If it turns up again it is stale and is not used.
    Missing = 2,
}

impl DriveState {
    pub fn from_u8(v: u8) -> Option<DriveState> {
        [DriveState::Ok, DriveState::Rebuilding, DriveState::Missing].into_iter().find(|s| *s as u8 == v)
    }
}

/// The identity a drive in slot `index` of pool `pool` is given; `salt`
/// tells a replacement from the drive it replaces.
pub fn drive_uuid(pool: u64, index: DriveId, salt: u64) -> u64 {
    let mut x = pool ^ (index as u64) << 48 ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ x >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ x >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ x >> 31
}

#[derive(Clone, Debug)]
pub struct Drive {
    pub id: DriveId,
    pub bytes: u64,
    pub uuid: u64,
    pub state: DriveState,
    /// Free slab numbers, highest first, so `pop` hands out the lowest.
    free: Vec<u32>,
    slabs: u32,
}

impl Drive {
    pub fn slabs(&self) -> u32 {
        self.slabs
    }
    pub fn free_slabs(&self) -> u32 {
        self.free.len() as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Parity members per chunk: 1 or 2.
    pub parity: u8,
    /// Widest chunk to build. Wider costs less parity but involves more
    /// drives in each write and rebuild.
    pub max_width: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Policy { parity: 2, max_width: 16 }
    }
}

impl Policy {
    /// The narrowest chunk: one data member plus the parity, a mirror.
    pub fn min_width(&self) -> usize {
        self.parity as usize + 1
    }

    fn check(&self) -> Result<(), String> {
        if !(1..=2).contains(&self.parity) {
            return Err("parity must be 1 or 2".into());
        }
        if self.max_width < self.min_width() {
            return Err(format!(
                "max width {} is below the minimum of {} for parity {}",
                self.max_width,
                self.min_width(),
                self.parity
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Pool {
    /// Tells this pool's drives and blocks from any other's.
    pub id: u64,
    /// Counts versions of the pool map.
    pub generation: u64,
    pub policy: Policy,
    pub drives: Vec<Drive>,
    pub chunks: Vec<Chunk>,
    /// The block device's address space, a slab's payload at a time:
    /// the chunk that holds each piece, and which of the chunk's
    /// pieces it is. A new pool's is its data chunks' pieces in order.
    pub table: Vec<(ChunkId, u16)>,
}

impl Pool {
    pub fn new(policy: Policy, drive_bytes: &[u64]) -> Result<Pool, String> {
        policy.check()?;
        if drive_bytes.len() > DriveId::MAX as usize {
            return Err("too many drives".into());
        }
        let drives = drive_bytes
            .iter()
            .enumerate()
            .map(|(i, &bytes)| {
                let slabs = u32::try_from(layout::slabs_on(bytes))
                    .map_err(|_| format!("drive {i} is too large"))?;
                Ok(Drive {
                    id: i as DriveId,
                    bytes,
                    uuid: drive_uuid(0, i as DriveId, 0),
                    state: DriveState::Ok,
                    free: (0..slabs).rev().collect(),
                    slabs,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Pool { id: 0, generation: 0, policy, drives, chunks: Vec::new(), table: Vec::new() })
    }

    /// Gives the pool its identity, and its drives theirs.
    pub fn with_id(mut self, id: u64) -> Pool {
        self.id = id;
        for d in &mut self.drives {
            d.uuid = drive_uuid(id, d.id, 0);
        }
        self
    }

    /// A pool as its map on disk describes it. Slabs in no chunk are
    /// free.
    pub fn from_parts(
        policy: Policy,
        id: u64,
        generation: u64,
        drives: Vec<(u64, u64, DriveState)>,
        chunks: Vec<(ChunkKind, Vec<SlabRef>)>,
        table: Option<Vec<(ChunkId, u16)>>,
    ) -> Result<Pool, String> {
        let sizes: Vec<u64> = drives.iter().map(|d| d.1).collect();
        let mut pool = Pool::new(policy, &sizes)?;
        pool.id = id;
        pool.generation = generation;
        for (d, (uuid, _, state)) in pool.drives.iter_mut().zip(&drives) {
            d.uuid = *uuid;
            d.state = *state;
        }
        let mut used: Vec<Vec<bool>> =
            pool.drives.iter().map(|d| vec![false; d.slabs as usize]).collect();
        for (i, (kind, members)) in chunks.into_iter().enumerate() {
            let mut on = std::collections::HashSet::new();
            for m in &members {
                let slot = used
                    .get_mut(m.drive as usize)
                    .and_then(|u| u.get_mut(m.slab as usize))
                    .ok_or("a chunk names a slab that does not exist")?;
                if std::mem::replace(slot, true) || !on.insert(m.drive) {
                    return Err("a slab or a drive is used twice".into());
                }
            }
            let fits = match kind {
                ChunkKind::Log => members.len() == LOG_COPIES,
                ChunkKind::Parity { parity } => {
                    parity == policy.parity && members.len() > parity as usize
                }
                ChunkKind::Free => members.is_empty(),
            };
            if !fits {
                return Err("a chunk has the wrong shape".into());
            }
            pool.chunks.push(Chunk { id: i as ChunkId, kind, members });
        }
        for (d, used) in pool.drives.iter_mut().zip(&used) {
            d.free.retain(|&s| !used[s as usize]);
        }
        pool.table = match table {
            None => pool.plain_table(),
            Some(table) => {
                let mut seen = std::collections::HashSet::new();
                for &(id, piece) in &table {
                    let c = pool.chunks.get(id as usize).ok_or("the table names a chunk that does not exist")?;
                    if piece >= c.pieces() || !seen.insert((id, piece)) {
                        return Err("the table names a piece that does not exist, or one twice".into());
                    }
                }
                table
            }
        };
        Ok(pool)
    }

    /// The table of a pool that has never been repacked: every piece
    /// of every data chunk, in order.
    pub fn plain_table(&self) -> Vec<(ChunkId, u16)> {
        self.chunks.iter().flat_map(|c| (0..c.pieces()).map(|p| (c.id, p))).collect()
    }

    /// Whether the pool is as one that has never been repacked, which
    /// older versions of the map can describe.
    pub fn is_plain(&self) -> bool {
        self.chunks.iter().all(|c| c.kind != ChunkKind::Free) && self.table == self.plain_table()
    }

    /// Pieces of `chunk` that the table uses.
    pub fn pieces_used(&self, chunk: ChunkId) -> usize {
        self.table.iter().filter(|e| e.0 == chunk).count()
    }

    fn release(&mut self, m: SlabRef) {
        let free = &mut self.drives[m.drive as usize].free;
        // Highest first.
        let at = free.partition_point(|&s| s > m.slab);
        free.insert(at, m.slab);
    }

    /// Gives up a data chunk that the table no longer uses: its slabs
    /// are free again.
    pub fn free_chunk(&mut self, chunk: ChunkId) -> Result<(), String> {
        let c = self.chunks.get(chunk as usize).ok_or("no such chunk")?;
        if !matches!(c.kind, ChunkKind::Parity { .. }) {
            return Err(format!("chunk {chunk} is not a data chunk"));
        }
        if self.pieces_used(chunk) > 0 {
            return Err(format!("chunk {chunk} is in use"));
        }
        let c = &mut self.chunks[chunk as usize];
        c.kind = ChunkKind::Free;
        for m in std::mem::take(&mut c.members) {
            self.release(m);
        }
        Ok(())
    }

    /// Takes one slab from each of the `want` whole drives with the most
    /// free slabs (ties to the lower id), or from fewer if fewer have any, but
    /// never fewer than `min`. Nothing is taken on failure.
    fn take(&mut self, min: usize, want: usize, kind: ChunkKind) -> Option<ChunkId> {
        let mut order: Vec<usize> = (0..self.drives.len())
            .filter(|&i| self.drives[i].state == DriveState::Ok && !self.drives[i].free.is_empty())
            .collect();
        if order.len() < min {
            return None;
        }
        order.sort_by_key(|&i| (std::cmp::Reverse(self.drives[i].free.len()), i));
        order.truncate(want);
        // Members in drive order: the chunk's layout should not depend on
        // how full each drive happened to be.
        order.sort_unstable();
        let members = order
            .into_iter()
            .map(|i| {
                let d = &mut self.drives[i];
                SlabRef { drive: d.id, slab: d.free.pop().expect("filtered on free") }
            })
            .collect();
        // An id that was given up, before a new one.
        match self.chunks.iter().position(|c| c.kind == ChunkKind::Free) {
            Some(i) => {
                self.chunks[i] = Chunk { id: i as ChunkId, kind, members };
                Some(i as ChunkId)
            }
            None => {
                let id = self.chunks.len() as ChunkId;
                self.chunks.push(Chunk { id, kind, members });
                Some(id)
            }
        }
    }

    /// One more data chunk at the end of the block device, or `None`
    /// when too few drives have space.
    pub fn alloc_chunk(&mut self) -> Option<ChunkId> {
        let id = self.alloc_spare()?;
        self.table.extend((0..self.chunks[id as usize].pieces()).map(|p| (id, p)));
        Some(id)
    }

    /// A data chunk that is not yet part of the block device.
    pub fn alloc_spare(&mut self) -> Option<ChunkId> {
        let p = self.policy;
        self.take(p.min_width(), p.max_width, ChunkKind::Parity { parity: p.parity })
    }

    /// Sets aside `slabs` slabs of log, each mirrored on `LOG_COPIES`
    /// drives.
    pub fn alloc_log(&mut self, slabs: u32) -> Result<(), String> {
        for _ in 0..slabs {
            self.take(LOG_COPIES, LOG_COPIES, ChunkKind::Log)
                .ok_or_else(|| format!("the log needs {LOG_COPIES} drives with free space"))?;
        }
        Ok(())
    }

    /// The slab a move of `member` of `chunk` to drive `to` would take:
    /// the lowest free one there. A chunk has at most one slab on any
    /// drive, so `to` may not hold another of its members.
    pub fn move_target(&self, chunk: ChunkId, member: usize, to: DriveId) -> Result<SlabRef, String> {
        let c = self.chunks.get(chunk as usize).ok_or("no such chunk")?;
        if member >= c.members.len() {
            return Err("the chunk has no such member".into());
        }
        if c.members.iter().any(|m| m.drive == to) {
            return Err(format!("chunk {chunk} already has a slab on drive {to}"));
        }
        let d = self.drives.get(to as usize).ok_or("no such drive")?;
        let slab = *d.free.last().ok_or(format!("drive {to} has no free slab"))?;
        Ok(SlabRef { drive: to, slab })
    }

    /// Moves `member` of `chunk` to drive `to`, freeing the slab it had.
    /// Returns the old and the new slab. Only the map changes here.
    pub fn move_member(
        &mut self,
        chunk: ChunkId,
        member: usize,
        to: DriveId,
    ) -> Result<(SlabRef, SlabRef), String> {
        let new = self.move_target(chunk, member, to)?;
        self.drives[to as usize].free.pop();
        let old = std::mem::replace(&mut self.chunks[chunk as usize].members[member], new);
        self.release(old);
        Ok((old, new))
    }

    /// One more drive, whole and with every slab free. Returns its id.
    pub fn add_drive(&mut self, bytes: u64, uuid: u64) -> Result<DriveId, String> {
        if self.drives.len() >= DriveId::MAX as usize {
            return Err("too many drives".into());
        }
        let slabs = u32::try_from(layout::slabs_on(bytes)).map_err(|_| "the drive is too large")?;
        if slabs == 0 {
            return Err("the drive is too small to hold a slab".into());
        }
        let id = self.drives.len() as DriveId;
        self.drives.push(Drive {
            id,
            bytes,
            uuid,
            state: DriveState::Ok,
            free: (0..slabs).rev().collect(),
            slabs,
        });
        Ok(id)
    }

    /// The next move towards free space spread evenly over the whole
    /// drives, which is what lets new chunks be wide: a member of a
    /// data chunk, and the drive it should go to. A move goes from a
    /// drive to one with at least two more free slabs, the emptiest
    /// first. `None` when no such move is left.
    pub fn level_move(&self) -> Option<(ChunkId, usize, DriveId)> {
        let mut by_free: Vec<&Drive> =
            self.drives.iter().filter(|d| d.state == DriveState::Ok).collect();
        by_free.sort_by_key(|d| (d.free.len(), d.id));
        for to in by_free.iter().rev() {
            for from in &by_free {
                if from.free.len() + 2 > to.free.len() {
                    break;
                }
                // Later chunks first: narrower, and further from where
                // a filesystem starts to fill.
                for c in self.chunks.iter().rev() {
                    if !matches!(c.kind, ChunkKind::Parity { .. }) || c.members.iter().any(|m| m.drive == to.id) {
                        continue;
                    }
                    if let Some(member) = c.members.iter().position(|m| m.drive == from.id) {
                        return Some((c.id, member, to.id));
                    }
                }
            }
        }
        None
    }

    /// The next step of repacking narrow chunks into wide ones: a new
    /// chunk, wider than the narrowest in use and not yet part of the
    /// block device, and the entries of the table whose pieces it
    /// should take over, in the order of its own pieces. A chunk
    /// already partly emptied goes first, then the narrowest. `None`,
    /// and nothing taken, when no wider chunk can be made.
    pub fn widen_step(&mut self) -> Option<(ChunkId, Vec<usize>)> {
        let width = |p: &Pool, id: ChunkId| p.chunks[id as usize].width();
        let narrowest = self.table.iter().map(|e| width(self, e.0)).min()?;
        let new = self.alloc_spare()?;
        let w = width(self, new);
        if w <= narrowest {
            self.free_chunk(new).expect("a spare is in no table");
            return None;
        }
        let mut from: Vec<usize> =
            (0..self.table.len()).filter(|&i| width(self, self.table[i].0) < w).collect();
        from.sort_by_key(|&i| {
            let (id, piece) = self.table[i];
            let c = &self.chunks[id as usize];
            let whole = self.pieces_used(id) == c.pieces() as usize;
            (whole, c.width(), std::cmp::Reverse(id), piece)
        });
        from.truncate(self.chunks[new as usize].pieces() as usize);
        Some((new, from))
    }

    /// Pieces of data chunks that the table does not use.
    pub fn spare_pieces(&self) -> Vec<(ChunkId, u16)> {
        let used: std::collections::HashSet<_> = self.table.iter().copied().collect();
        let all = self.chunks.iter().flat_map(|c| (0..c.pieces()).map(|p| (c.id, p)));
        all.filter(|e| !used.contains(e)).collect()
    }

    /// Allocates data chunks until no more fit.
    pub fn fill(&mut self) {
        while self.alloc_chunk().is_some() {}
    }

    pub fn data_bytes(&self) -> u64 {
        self.table.len() as u64 * layout::slab_payload()
    }

    pub fn raw_bytes(&self) -> u64 {
        self.drives.iter().map(|d| d.bytes).sum()
    }

    /// Slabs no chunk can use: free, but on too few drives.
    pub fn stranded_slabs(&self) -> u64 {
        self.drives.iter().map(|d| d.free.len() as u64).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{slab_payload, RESERVED_HEAD, RESERVED_TAIL, SLAB};
    use std::collections::HashSet;

    /// A drive that provides exactly `n` slabs.
    fn slabs(n: u64) -> u64 {
        n * SLAB + RESERVED_HEAD + RESERVED_TAIL
    }

    fn filled(parity: u8, max_width: usize, sizes: &[u64]) -> Pool {
        let drives: Vec<u64> = sizes.iter().map(|&n| slabs(n)).collect();
        let mut p = Pool::new(Policy { parity, max_width }, &drives).unwrap();
        p.fill();
        p
    }

    fn data_slabs(p: &Pool) -> u64 {
        p.data_bytes() / slab_payload()
    }

    /// No slab is used twice, no chunk has two slabs on one drive, and
    /// every slab is either in a chunk or free.
    fn check_invariants(p: &Pool) {
        let mut seen = HashSet::new();
        for c in &p.chunks {
            let drives: HashSet<_> = c.members.iter().map(|m| m.drive).collect();
            assert_eq!(drives.len(), c.width(), "chunk {} repeats a drive", c.id);
            for m in &c.members {
                assert!(m.slab < p.drives[m.drive as usize].slabs());
                assert!(seen.insert((m.drive, m.slab)), "slab used twice");
            }
            match c.kind {
                ChunkKind::Parity { parity } => {
                    assert!(c.width() > parity as usize);
                    assert!(c.width() <= p.policy.max_width);
                }
                ChunkKind::Log => assert_eq!(c.width(), LOG_COPIES),
                ChunkKind::Free => assert_eq!(c.width(), 0),
            }
        }
        let total: u64 = p.drives.iter().map(|d| d.slabs() as u64).sum();
        assert_eq!(seen.len() as u64 + p.stranded_slabs(), total);
    }

    #[test]
    fn equal_drives_lose_exactly_the_parity() {
        let p = filled(2, 16, &[100; 6]);
        check_invariants(&p);
        assert_eq!(data_slabs(&p), 400);
        assert_eq!(p.stranded_slabs(), 0);
        let p = filled(1, 16, &[100; 6]);
        assert_eq!(data_slabs(&p), 500);
    }

    #[test]
    fn the_design_example() {
        // 12, 12, 12, 8, 8 and 4 TB, in units of 1 slab per TB.
        let sizes = [12, 12, 12, 8, 8, 4];
        let p = filled(2, 16, &sizes);
        check_invariants(&p);
        assert_eq!(data_slabs(&p), 32); // total minus the two largest
        assert_eq!(p.stranded_slabs(), 0);
        let p = filled(1, 16, &sizes);
        assert_eq!(data_slabs(&p), 44); // total minus the largest
    }

    #[test]
    fn a_lopsided_pool_strands_space() {
        // Two drives cannot hold a double-parity chunk at all.
        let p = filled(2, 16, &[10, 10]);
        assert_eq!(p.chunks.len(), 0);
        assert_eq!(p.stranded_slabs(), 20);
        // One big drive among small ones: only as many chunks as the
        // small drives allow.
        let p = filled(2, 16, &[100, 5, 5]);
        check_invariants(&p);
        assert_eq!(data_slabs(&p), 5);
        assert_eq!(p.stranded_slabs(), 95);
    }

    #[test]
    fn max_width_is_respected_and_uses_the_fullest_drives() {
        let p = filled(2, 4, &[10; 6]);
        check_invariants(&p);
        assert!(p.chunks.iter().all(|c| c.width() <= 4));
        // 60 slabs in chunks of 4, two of them data.
        assert_eq!(data_slabs(&p), 30);
    }

    #[test]
    fn the_log_is_on_three_drives() {
        let drives: Vec<u64> = [10, 10, 10, 10].iter().map(|&n| slabs(n)).collect();
        let mut p = Pool::new(Policy::default(), &drives).unwrap();
        p.alloc_log(4).unwrap();
        p.fill();
        check_invariants(&p);
        assert_eq!(p.chunks.iter().filter(|c| c.kind == ChunkKind::Log).count(), 4);
        // 40 slabs, 12 in the log, 28 in width-4 chunks.
        assert_eq!(data_slabs(&p), 14);
        let mut two = Pool::new(Policy::default(), &drives[..2]).unwrap();
        assert!(two.alloc_log(1).is_err());
    }

    #[test]
    fn a_member_moves_to_a_free_slab() {
        let mut p = Pool::new(Policy { parity: 2, max_width: 3 }, &[slabs(2); 5]).unwrap();
        let c = p.alloc_chunk().unwrap();
        check_invariants(&p);
        let before = p.chunks[c as usize].members.clone();
        let inside = before[1].drive;
        let outside = (0..5).find(|d| before.iter().all(|m| m.drive != *d)).unwrap();
        assert!(p.move_member(c, 1, inside).is_err(), "two slabs of a chunk on one drive");
        assert!(p.move_member(c, 9, outside).is_err());
        let free = p.drives[outside as usize].free_slabs();
        let (old, new) = p.move_member(c, 1, outside).unwrap();
        assert_eq!(old, before[1]);
        assert_eq!(p.chunks[c as usize].members[1], new);
        assert_eq!(p.drives[outside as usize].free_slabs(), free - 1);
        assert_eq!(p.drives[old.drive as usize].free_slabs(), p.drives[old.drive as usize].slabs());
        check_invariants(&p);
        // The freed slab is handed out again, lowest first.
        let (_, back) = p.move_member(c, 1, old.drive).unwrap();
        assert_eq!(back, old);
        check_invariants(&p);
    }

    #[test]
    fn a_new_drive_is_levelled_into_and_makes_room() {
        // Five full drives of 12 slabs, chunks five wide; a sixth comes.
        let mut p = filled(2, 16, &[12; 5]);
        let before = data_slabs(&p);
        assert_eq!((before, p.stranded_slabs()), (36, 0));
        assert!(p.level_move().is_none(), "nothing to level in a full pool");
        let new = p.add_drive(slabs(12), 77).unwrap();
        assert_eq!((new, p.drives[5].free_slabs()), (5, 12));
        assert!(p.add_drive(RESERVED_HEAD + RESERVED_TAIL + SLAB - 1, 78).is_err());
        let mut moves = 0;
        while let Some((chunk, member, to)) = p.level_move() {
            let (old, new) = p.move_member(chunk, member, to).unwrap();
            assert_ne!(old.drive, new.drive);
            moves += 1;
            check_invariants(&p);
        }
        // Twelve free slabs over six drives: two each.
        assert_eq!(moves, 10);
        assert!(p.drives.iter().all(|d| d.free_slabs() == 2));
        p.fill();
        check_invariants(&p);
        // Two chunks six wide: four data slabs each.
        assert_eq!((data_slabs(&p), p.stranded_slabs()), (before + 8, 0));
        assert_eq!(p.chunks.last().unwrap().width(), 6);
    }

    #[test]
    fn levelling_and_filling_leave_missing_drives_alone() {
        let mut p = Pool::new(Policy { parity: 2, max_width: 4 }, &[slabs(4); 6]).unwrap();
        p.alloc_chunk().unwrap();
        p.drives[5].state = DriveState::Missing;
        while let Some((chunk, member, to)) = p.level_move() {
            assert_ne!(to, 5);
            assert_ne!(p.chunks[chunk as usize].members[member].drive, 5);
            p.move_member(chunk, member, to).unwrap();
        }
        let first = p.chunks.len();
        p.fill();
        assert!(p.chunks.len() > first);
        assert!(p.chunks[first..].iter().all(|c| c.members.iter().all(|m| m.drive != 5)));
    }

    #[test]
    fn bad_policies_are_refused() {
        assert!(Pool::new(Policy { parity: 3, max_width: 8 }, &[]).is_err());
        assert!(Pool::new(Policy { parity: 2, max_width: 2 }, &[]).is_err());
    }

    /// Many random pools: the invariants hold, and nothing more could
    /// have been allocated.
    #[test]
    fn random_pools() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..2000 {
            let n = 1 + next(9) as usize;
            let sizes: Vec<u64> = (0..n).map(|_| next(40)).collect();
            let parity = 1 + next(2) as u8;
            let max_width = parity as usize + 1 + next(8) as usize;
            let p = filled(parity, max_width, &sizes);
            check_invariants(&p);
            let with_space = p.drives.iter().filter(|d| d.free_slabs() > 0).count();
            assert!(with_space < p.policy.min_width(), "stopped early: {sizes:?}");
        }
    }
}
