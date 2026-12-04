//! The stripe engine: reads and writes of the block device turned into
//! verified reads and parity-consistent writes on the drives.
//!
//! A write to part of a stripe is a transaction: the stripe's new
//! units, their checksum blocks and, the first time, the chunk's
//! written-stripe bitmap. It is appended to the write-ahead log on three
//! drives and flushed there before any of it is written in place, so a
//! power cut leaves either the whole update or none of it.
//!
//! A write of a whole stripe does not send its data through the log. It
//! logs an intent, and once that is durable writes the stripe in place.
//! If the power goes meanwhile, replay settles the stripe: whatever mix
//! of old and new blocks the drives hold becomes its content, with
//! parity and checksums to match. That is allowed because, as on any
//! disk with a write cache, a write is only promised to survive once a
//! later `flush` has returned. Until the next checkpoint such a stripe
//! is unsettled, and two things force a checkpoint first: a flush, and a
//! logged write to that stripe. Otherwise replaying an older record
//! could undo newer data that was only ever written in place.
//!
//! Logged writes are not synced one by one either. A record goes to the
//! log's three copies and the write is acknowledged; its blocks wait in
//! memory, where every read of the drives finds them. The log is synced
//! and the waiting blocks written in place when a flush asks, when
//! enough has gathered, or before anything is written in place directly
//! (a whole stripe, a repair): nothing reaches its place on a drive
//! before the record that describes it is durable. A power cut loses
//! the records that were not synced, always from some point onwards,
//! which is again what a write cache is allowed to lose.
//!
//! Repairs are written in place without the log: they only put back
//! what the stripe already said.
//!
//! The array describes itself on its drives (`meta`): it is put back
//! together from whichever of them are handed over, in any order. A
//! drive that is absent is marked missing in the pool map before any
//! write goes on without it, so that if it turns up later it is known
//! to be stale. A replacement is marked as rebuilding until it is whole,
//! and a rebuild cut short starts again.
//!
//! Not here yet: dropping a drive that fails writes, adding and removing
//! drives, and the cheaper intent-only log record for whole-stripe
//! writes (every write is logged in full).

use crate::alloc::{
    drive_uuid, Chunk, ChunkId, ChunkKind, DriveId, DriveState, Pool, Step, LOG_COPIES,
};
use crate::crc::crc32c;
use crate::dev::Dev;
use crate::geom::{
    bitmap_offset, csum_place, slab_offset, unit_offset, AddrMap, Shape, BLOCKS_PER_UNIT,
};
use crate::layout::{units_per_slab, BLOCK, CSUM_REGION, SLAB, SLAB_HEADER, STRIPE_UNIT};
use crate::log::{encode_super, parse_header, parse_super, Txn, MAX_EXTENTS};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use crate::meta::{encode_map, map_area, tail_super, MapHeader, Superblock, MAP_AREAS};
use crate::parity;

const B: usize = BLOCK as usize;
const SU: usize = STRIPE_UNIT as usize;
const BPU: usize = BLOCKS_PER_UNIT;

type Csums = [u32; BPU];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Offset or length is not a whole number of blocks.
    Unaligned,
    OutOfRange,
    /// More of this stripe is gone than its parity can restore.
    DataLoss { chunk: ChunkId, stripe: u64 },
    /// The log could not be written or read: the write is not
    /// acknowledged, or the array cannot be opened.
    Io,
    /// The pool has no log chunk.
    NoLog,
    /// None of the drives carries a pool.
    NotAPool,
    /// The drives belong to more than one pool.
    MixedPools,
    /// Opening with these drives would leave more of the pool's drives
    /// without their data than its parity covers. Nothing is changed.
    TooFewDrives,
    /// The slab cannot go where it was asked to: not a data chunk's,
    /// or the drive is not there and whole, has no free slab, or
    /// already holds a slab of the chunk.
    CannotMove,
    /// The drive cannot join the pool: too small for a slab, or the
    /// pool has as many drives as it can name.
    CannotAdd,
    /// The pool uses a format feature this build does not know. Nothing
    /// is changed.
    TooNew,
    /// The drive cannot be taken out: there is no such drive in the
    /// pool, or too few would be left for a chunk or for the log.
    CannotRemove,
    /// The other drives have too little free space for what the drive
    /// holds. Nothing is changed; the device must be made smaller
    /// first.
    NoRoom,
    /// The job was asked to give up before it was done.
    Stopped,
}

/// Blocks put right, by what was wrong with them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Data blocks that were unreadable or failed their checksum.
    pub data_repaired: u64,
    /// The same for parity blocks.
    pub parity_repaired: u64,
    /// Blocks that were right while a copy of their checksum was not.
    pub csum_repaired: u64,
    /// Stripes whose parity passed its checksum but did not match the
    /// data, found by scrub.
    pub parity_rewritten: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubReport {
    pub stripes: u64,
    pub repaired: Stats,
    pub lost: Vec<(ChunkId, u64)>,
    /// It was asked to give up before the end.
    pub stopped: bool,
}

/// What a block's checksum should be, from the copies that could be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// No copy was readable: the block cannot be checked.
    Unknown,
    Known(u32),
    /// Two copies disagree and nothing breaks the tie.
    Either(u32, u32),
}

impl Expect {
    /// `own` is the copy on the block's own drive, `off` the copies on
    /// other drives. The other drives decide where they can: a drive that
    /// lost a write still has the old block and its old checksum, and
    /// they agree with each other.
    fn from(own: Option<u32>, off: &[u32]) -> Expect {
        match *off {
            [] => own.map_or(Expect::Unknown, Expect::Known),
            [a] => Expect::Known(a),
            [a, b] if a == b => Expect::Known(a),
            [a, b] => match own {
                Some(o) if o == a || o == b => Expect::Known(o),
                _ => Expect::Either(a, b),
            },
            _ => unreachable!("at most two copies on other drives"),
        }
    }

    fn accepts(&self, crc: u32) -> bool {
        match *self {
            Expect::Unknown => true,
            Expect::Known(a) => crc == a,
            Expect::Either(a, b) => crc == a || crc == b,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Seen {
    Good,
    /// Read, but its checksum does not match.
    Suspect,
    /// Not readable: the drive is gone or the sector is bad.
    Missing,
}

/// Bytes of logged writes that may wait before the log is synced
/// unasked.
const WAITING_LIMIT: usize = 16 << 20;
/// Checksum blocks kept in memory: 64 MiB, the checksums of 64 GiB.
const CSUM_CACHE_BLOCKS: usize = 16 << 10;
/// The longest single write when waiting blocks go to their drives.
const APPLY_RUN: usize = 4 << 20;
/// Partial stripes held back in the hope of the rest: at most this
/// many, then all go to the log.
const OPEN_STRIPES: usize = 64;
/// Stripe units read ahead and kept at most: 64 MiB.
const AHEAD_UNITS: usize = 1024;
/// Stripes read ahead at a time by scrub, rebuild and slab moves.
const AHEAD_STRIPES: usize = 64;
/// The same while requests are being let in between batches: they
/// wait for the batch that is under way.
const SERVED_STRIPES: usize = 8;

/// A transaction, the whole-stripe writes its intents announce, and the
/// stripes its logged writes touch.
type Group = (Txn, Vec<Whole>, Vec<(ChunkId, u64)>);

/// A whole-stripe write that a transaction's intent announces.
struct Whole {
    c: Chunk,
    sh: Shape,
    s: u64,
    st: Stripe,
}

/// Part of a stripe's data, written but not yet given to the log or
/// the drives: if the rest of the stripe follows, as it does in a
/// stream of writes, the stripe is written whole, with nothing read
/// back to work its parity out.
struct Partial {
    /// The stripe's data, as far as it has been written.
    data: Vec<u8>,
    /// Which of its blocks have been.
    have: Vec<bool>,
    missing: usize,
}

impl Partial {
    fn new(stripe_bytes: usize) -> Partial {
        let blocks = stripe_bytes / B;
        Partial { data: vec![0u8; stripe_bytes], have: vec![false; blocks], missing: blocks }
    }

    fn put(&mut self, within: usize, src: &[u8]) {
        self.data[within..within + src.len()].copy_from_slice(src);
        for have in &mut self.have[within / B..(within + src.len()) / B] {
            self.missing -= usize::from(!std::mem::replace(have, true));
        }
    }

    /// The runs of blocks that have been written: where each starts
    /// in the stripe, and its bytes.
    fn runs(&self) -> Vec<(usize, &[u8])> {
        let mut runs = Vec::new();
        let mut b = 0;
        while b < self.have.len() {
            let start = b;
            while b < self.have.len() && self.have[b] == self.have[start] {
                b += 1;
            }
            if self.have[start] {
                runs.push((start * B, &self.data[start * B..b * B]));
            }
        }
        runs
    }
}

/// One stripe in memory: a unit per slot, data first, then P, then Q.
struct Stripe {
    units: Vec<Vec<u8>>,
}

impl Stripe {
    fn zeroed(width: usize) -> Stripe {
        Stripe { units: vec![vec![0u8; SU]; width] }
    }

    fn compute_parity(&mut self, sh: &Shape) {
        let (data, par) = self.units.split_at_mut(sh.data());
        let data: Vec<&[u8]> = data.iter().map(|u| &u[..]).collect();
        match par {
            [p] => parity::compute(&data, p, None),
            [p, q] => parity::compute(&data, p, Some(q)),
            _ => unreachable!(),
        }
    }
}

fn csums_of(unit: &[u8]) -> Csums {
    std::array::from_fn(|b| crc32c(&unit[b * B..(b + 1) * B]))
}

/// What each block of a unit should hash to, given the copies of its
/// checksums.
fn expected(copies: &[Option<Csums>]) -> [Expect; BPU] {
    std::array::from_fn(|b| {
        let off: Vec<u32> = copies[1..].iter().flatten().map(|v| v[b]).collect();
        Expect::from(copies[0].map(|v| v[b]), &off)
    })
}

pub struct Array<D: Dev> {
    pool: Pool,
    /// By drive id; `None` is a drive that is gone.
    devs: Vec<Option<D>>,
    map: AddrMap,
    /// By chunk id: one bit per stripe, set once the stripe is written.
    /// An unwritten stripe reads as zeros whatever is on the drives.
    written: Vec<Vec<u64>>,
    /// The pool map in memory is newer than the one on the drives.
    map_stale: bool,
    /// The generation of the last map written whole to the drives.
    map_on_drives: u64,
    /// Stripes written whole, in place, since the last checkpoint.
    unsettled: HashSet<(ChunkId, u64)>,
    /// Stripes with logged writes since the last checkpoint. Replay
    /// would write those records over anything put in place later, so
    /// until then such a stripe is not written whole in place.
    in_log: HashSet<(ChunkId, u64)>,
    /// Checksum blocks as the transactions being put together will leave
    /// them, by drive and offset: a later stripe of the same request
    /// must build on an earlier one's entries, not on the drive's.
    csum_pending: RefCell<HashMap<(DriveId, u64), Vec<u8>>>,
    /// Logged transactions not yet written in place, oldest first, and
    /// the newest image of each of their blocks by drive and offset.
    waiting: Vec<Txn>,
    /// Stripes written in part and held back, by chunk and stripe. A
    /// power cut loses them, as it may any write not yet flushed.
    open: std::collections::BTreeMap<(ChunkId, u64), Partial>,
    /// Drives that refused a write or a flush and are to be given up.
    sick: RefCell<Vec<DriveId>>,
    /// Giving up drives is under way.
    evicting: bool,
    /// Stripe units read ahead of their use, by drive and offset, as
    /// they were on the drives; any write to a drive empties this.
    ahead: RefCell<HashMap<(DriveId, u64), Vec<u8>>>,
    /// Called by long jobs (scrub, rebuild, slab moves, repacks) every
    /// so many stripes, with the array in a state any request may
    /// find it in: whoever serves the array answers what is waiting.
    breather: Option<Breather<D>>,
    /// While a slab is moved or a chunk repacked: the stripes written
    /// or discarded since, which must be copied again.
    dirty: Option<HashSet<(ChunkId, u64)>>,
    stopping: bool,
    /// Checksum blocks as they are on the drives, by drive and offset,
    /// so that a read need not fetch three of them for every unit.
    csum_cache: RefCell<HashMap<(DriveId, u64), Vec<u8>>>,
    waiting_blocks: HashMap<(DriveId, u64), Vec<u8>>,
    waiting_bytes: usize,
    log: LogPos,
    pub stats: Stats,
    /// Times the log filled and was started again.
    pub log_resets: u64,
    /// Drives given up for refusing a write or a flush.
    pub evicted: u64,
}

/// Where the log stands. The log area is the log chunks' slabs end to
/// end, in blocks; block 0 is the super block.
struct LogPos {
    chunks: Vec<ChunkId>,
    /// Blocks of the area in use; a record never crosses this.
    limit: u64,
    /// Where the next record goes.
    head: u64,
    /// Its sequence number.
    seq: u64,
}

/// What a long job calls to let requests in.
pub type Breather<D> = Box<dyn FnMut(&mut Array<D>) + Send>;

const SLAB_BLOCKS: u64 = SLAB / BLOCK;
const BITMAP_WORDS: usize = units_per_slab().div_ceil(64) as usize;

impl<D: Dev> Array<D> {
    fn bare(pool: Pool, devs: Vec<Option<D>>) -> Result<Array<D>, Error> {
        assert_eq!(devs.len(), pool.drives.len());
        let chunks: Vec<ChunkId> =
            pool.chunks.iter().filter(|c| c.kind == ChunkKind::Log).map(|c| c.id).collect();
        if chunks.is_empty() {
            return Err(Error::NoLog);
        }
        let log = LogPos { limit: chunks.len() as u64 * SLAB_BLOCKS, chunks, head: 1, seq: 1 };
        let mut pool = pool;
        // A chunk no piece of which is in use was being filled by a
        // repack that did not finish.
        for id in 0..pool.chunks.len() as ChunkId {
            if Shape::of(&pool.chunks[id as usize]).is_some() && pool.pieces_used(id) == 0 {
                pool.free_chunk(id).expect("a data chunk not in use");
            }
        }
        let written = vec![vec![0u64; BITMAP_WORDS]; pool.chunks.len()];
        let pool_generation = pool.generation;
        let map = AddrMap::new(&pool);
        Ok(Array {
            pool,
            devs,
            map,
            written,
            map_stale: false,
            map_on_drives: pool_generation,
            unsettled: HashSet::new(),
            in_log: HashSet::new(),
            csum_pending: RefCell::new(HashMap::new()),
            waiting: Vec::new(),
            open: std::collections::BTreeMap::new(),
            sick: RefCell::new(Vec::new()),
            evicting: false,
            csum_cache: RefCell::new(HashMap::new()),
            breather: None,
            dirty: None,
            stopping: false,
            ahead: RefCell::new(HashMap::new()),
            waiting_blocks: HashMap::new(),
            waiting_bytes: 0,
            log,
            stats: Stats::default(),
            log_resets: 0,
            evicted: 0,
        })
    }

    /// A new, empty array on the pool's drives, in the pool's order.
    /// Whatever an older pool left on them is ignored from now on.
    pub fn create(pool: Pool, devs: Vec<D>) -> Result<Array<D>, Error> {
        let mut a = Self::bare(pool, devs.into_iter().map(Some).collect())?;
        for d in &a.pool.drives {
            let dev = a.devs[d.id as usize].as_ref().expect("create is given every drive");
            let sb = Superblock { pool: a.pool.id, uuid: d.uuid, index: d.id }.encode();
            dev.write(0, &sb).map_err(|_| Error::Io)?;
            dev.write(tail_super(dev.size()), &sb).map_err(|_| Error::Io)?;
        }
        a.write_map()?;
        a.log_write(0, &encode_super(a.log.seq, a.pool.id))?;
        a.log_flush()?;
        Ok(a)
    }

    /// The pool these drives carry, by its newest whole map, and each
    /// drive in its place if that map still expects it. Reads only.
    fn find(devs: Vec<D>) -> Result<(Pool, Vec<Option<D>>), Error> {
        let mut blk = vec![0u8; B];
        let mut found: Vec<(Superblock, D)> = Vec::new();
        for dev in devs {
            let mut too_new = false;
            let sb = [0, tail_super(dev.size())].into_iter().find_map(|off| {
                dev.read(off, &mut blk).ok()?;
                too_new |= crate::meta::too_new(&blk);
                Superblock::parse(&blk)
            });
            if too_new {
                return Err(Error::TooNew);
            }
            if let Some(sb) = sb {
                found.push((sb, dev));
            }
        }
        let id = found.first().ok_or(Error::NotAPool)?.0.pool;
        if found.iter().any(|(sb, _)| sb.pool != id) {
            return Err(Error::MixedPools);
        }

        // The newest whole map on any drive.
        let mut newest: Option<Pool> = None;
        for (_, dev) in &found {
            for area in MAP_AREAS {
                if dev.read(area, &mut blk).is_err() {
                    continue;
                }
                if crate::meta::too_new(&blk) {
                    return Err(Error::TooNew);
                }
                let Some(header) = MapHeader::parse(&blk) else { continue };
                if header.pool != id
                    || newest.as_ref().is_some_and(|p| p.generation >= header.generation)
                {
                    continue;
                }
                let mut body = vec![0u8; header.body_bytes()];
                if dev.read(area + BLOCK, &mut body).is_ok() {
                    newest = header.decode(&body).or(newest);
                }
            }
        }
        let pool = newest.ok_or(Error::NotAPool)?;

        // Each drive goes to its place if the map still expects it.
        let mut slots: Vec<Option<D>> = pool.drives.iter().map(|_| None).collect();
        for (sb, dev) in found {
            let i = sb.index as usize;
            let expected = pool
                .drives
                .get(i)
                .is_some_and(|d| d.uuid == sb.uuid && !d.state.gone());
            if expected && slots[i].is_none() {
                slots[i] = Some(dev);
            }
        }
        Ok((pool, slots))
    }

    /// The pool on these drives as its map describes it, and which of
    /// its drives are among them. Nothing is written, so this is safe
    /// while the pool is being served; the map may then be a moment
    /// old.
    pub fn look(devs: Vec<D>) -> Result<(Pool, Vec<bool>), Error> {
        let (pool, slots) = Self::find(devs)?;
        Ok((pool, slots.iter().map(Option::is_some).collect()))
    }

    /// The array on these drives, in any order, as a power cut or a
    /// clean stop left it. Drives that are not of the pool, or that the
    /// pool had already given up, are left alone. Drives of the pool
    /// that are not here are given up now.
    pub fn assemble(devs: Vec<D>) -> Result<Array<D>, Error> {
        let (mut pool, slots) = Self::find(devs)?;
        // Giving up a drive is for good. It is refused if that would
        // leave more drives without their data than parity covers: the
        // absent ones may only be unplugged, or these may be the stale
        // ones.
        let mut given_up = 0;
        for (d, slot) in pool.drives.iter_mut().zip(&slots) {
            if slot.is_none() && !d.state.gone() {
                d.state = DriveState::Missing;
                given_up += 1;
            }
        }
        let without = pool.drives.iter().filter(|d| d.state.lacking()).count();
        if given_up > 0 && without > pool.policy.parity as usize {
            return Err(Error::TooFewDrives);
        }

        let mut a = Self::bare(pool, slots)?;
        a.write_map()?;
        let intents = a.replay()?;
        a.load_bitmaps();
        for (chunk, stripe) in intents {
            a.settle(chunk, stripe);
        }
        a.checkpoint()?;
        Ok(a)
    }

    /// Writes the pool map, as a new generation, to every drive that is
    /// there.
    fn write_map(&mut self) -> Result<(), Error> {
        self.map_stale = true;
        self.pool.generation += 1;
        // Never over the last map known to be whole on the drives: if
        // an earlier try failed part-way, that map is in the other
        // area, which this generation must not be.
        if map_area(self.pool.generation) == map_area(self.map_on_drives) {
            self.pool.generation += 1;
        }
        let bytes = encode_map(&self.pool);
        let at = map_area(self.pool.generation);
        // A drive that will not take the map is one to give up; the
        // map is on the drives if it is whole on any of them.
        let drives: Vec<DriveId> =
            (0..self.devs.len() as DriveId).filter(|&d| self.writable(d).is_some()).collect();
        let took = self.write_many(drives.iter().map(|&d| (d, at, &bytes[..])).collect());
        let took: Vec<DriveId> = drives.into_iter().zip(took).filter(|t| t.1).map(|t| t.0).collect();
        if !self.flush_many(took).contains(&true) {
            return Err(Error::Io);
        }
        self.map_stale = false;
        self.map_on_drives = self.pool.generation;
        Ok(())
    }

    /// Uses only the first `bytes` of the log area, so that it fills and
    /// starts again sooner.
    pub fn set_log_limit(&mut self, bytes: u64) -> Result<(), Error> {
        let limit = (bytes / BLOCK).min(self.log.chunks.len() as u64 * SLAB_BLOCKS);
        assert!(limit >= 2);
        if self.log.head > limit {
            self.checkpoint()?;
        }
        self.log.limit = limit;
        Ok(())
    }

    pub fn size(&self) -> u64 {
        self.map.size()
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    pub fn map(&self) -> &AddrMap {
        &self.map
    }

    /// Takes a drive out, as if it had died, and records that it is
    /// gone. If that cannot be recorded now, no write is accepted until
    /// it has been.
    pub fn fail_drive(&mut self, drive: DriveId) -> Option<D> {
        self.forget_csums();
        let dev = self.devs[drive as usize].take();
        self.pool.drives[drive as usize].state = DriveState::Missing;
        self.map_stale = true;
        let _ = self.write_map();
        // Unsettled stripes lean on every drive; settle them now.
        let _ = self.checkpoint();
        dev
    }

    /// A drive to read from: there, and holding all it should.
    fn readable(&self, drive: DriveId) -> Option<&D> {
        let d = drive as usize;
        self.devs[d].as_ref().filter(|_| self.pool.drives[d].state == DriveState::Ok)
    }

    fn writable(&self, drive: DriveId) -> Option<&D> {
        self.devs[drive as usize].as_ref()
    }

    /// Has long jobs call `f` between batches of stripes, to read and
    /// write the array as it likes. Without one they run through.
    pub fn set_breather(&mut self, f: Option<Breather<D>>) {
        self.breather = f;
    }

    /// Lets requests in. Anything may have been read, written, flushed
    /// or discarded when this returns; nothing else has changed.
    /// `Stopped` if the job was meanwhile asked to give up.
    fn breathe(&mut self) -> Result<(), Error> {
        if let Some(mut f) = self.breather.take() {
            f(self);
            self.breather = Some(f);
        }
        if self.stopping {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    /// Asks the long job that is running, and any started later, to
    /// give up at its next pause: a slab move or a repack leaves no
    /// trace, a rebuild or the emptying of a drive carries on when
    /// asked again.
    pub fn stop_jobs(&mut self, stop: bool) {
        self.stopping = stop;
    }

    /// Stripes a long job does between pauses.
    fn batch(&self) -> usize {
        if self.breather.is_some() {
            SERVED_STRIPES
        } else {
            AHEAD_STRIPES
        }
    }

    /// Notes that a stripe's data is changing, for a job that is
    /// copying it.
    fn touch(&mut self, chunk: ChunkId, stripe: u64) {
        if let Some(dirty) = &mut self.dirty {
            dirty.insert((chunk, stripe));
        }
    }

    fn is_written(&self, chunk: ChunkId, stripe: u64) -> bool {
        self.written[chunk as usize][(stripe / 64) as usize] & (1 << (stripe % 64)) != 0
    }

    fn clear_written(&mut self, chunk: ChunkId, stripe: u64) {
        self.written[chunk as usize][(stripe / 64) as usize] &= !(1 << (stripe % 64));
    }

    fn set_written(&mut self, chunk: ChunkId, stripe: u64) {
        self.written[chunk as usize][(stripe / 64) as usize] |= 1 << (stripe % 64);
    }

    fn check(&self, off: u64, len: usize) -> Result<(), Error> {
        if !off.is_multiple_of(BLOCK) || !len.is_multiple_of(B) {
            return Err(Error::Unaligned);
        }
        if off.checked_add(len as u64).is_none_or(|end| end > self.size()) {
            return Err(Error::OutOfRange);
        }
        Ok(())
    }

    // ---- the log ----

    /// The pieces of the log area that `blocks` blocks from `at` fall
    /// in: log chunk, block within its slabs, and byte range of the
    /// caller's buffer.
    fn log_pieces(&self, at: u64, blocks: u64) -> Vec<(ChunkId, u64, std::ops::Range<usize>)> {
        let mut out = Vec::new();
        let (mut at, mut left, mut done) = (at, blocks, 0usize);
        while left > 0 {
            let within = at % SLAB_BLOCKS;
            let n = left.min(SLAB_BLOCKS - within);
            let id = self.log.chunks[(at / SLAB_BLOCKS) as usize];
            out.push((id, within, done..done + n as usize * B));
            at += n;
            left -= n;
            done += n as usize * B;
        }
        out
    }

    /// Writes to every copy of the log whose drive is there. At least
    /// one must be, and none may fail.
    fn log_write(&self, at: u64, data: &[u8]) -> Result<(), Error> {
        for (id, within, range) in self.log_pieces(at, (data.len() / B) as u64) {
            let copies = self.pool.chunks[id as usize]
                .members
                .iter()
                .filter(|m| self.writable(m.drive).is_some())
                .map(|m| (m.drive, slab_offset(*m) + within * BLOCK, &data[range.clone()]))
                .collect();
            if !self.write_many(copies).contains(&true) {
                return Err(Error::Io);
            }
        }
        Ok(())
    }

    fn log_flush(&self) -> Result<(), Error> {
        for &id in &self.log.chunks {
            let members = &self.pool.chunks[id as usize].members;
            let there = members.iter().map(|m| m.drive).filter(|&d| self.writable(d).is_some());
            if !self.flush_many(there.collect()).contains(&true) {
                return Err(Error::Io);
            }
        }
        Ok(())
    }

    /// Reads from one copy of the log.
    fn log_read(&self, copy: usize, at: u64, buf: &mut [u8]) -> bool {
        // Each slab's part from copy `copy` if it can be read, else
        // from another: the copies hold the same bytes, and the caller
        // checks what it gets.
        self.log_pieces(at, (buf.len() / B) as u64).into_iter().all(|(id, within, range)| {
            (0..LOG_COPIES).any(|k| {
                let m = self.pool.chunks[id as usize].members[(copy + k) % LOG_COPIES];
                self.readable(m.drive).is_some_and(|dev| {
                    dev.read(slab_offset(m) + within * BLOCK, &mut buf[range.clone()]).is_ok()
                })
            })
        })
    }

    /// Does a transaction's writes in place, on the drives that are
    /// there.
    fn apply(&self, txn: &Txn) {
        for e in &txn.extents {
            self.dw(e.drive, e.off, &e.data);
        }
    }

    /// Makes everything written in place durable, then starts the log
    /// again from its first block.
    fn checkpoint(&mut self) -> Result<(), Error> {
        self.sync_log()?;
        self.flush_drives();
        // A drive that failed just now holds stripes that are not
        // settled; it goes first, and that checkpoints again.
        if !self.evicting && !self.sick.borrow().is_empty() {
            return self.evict();
        }
        self.log_write(0, &encode_super(self.log.seq, self.pool.id))?;
        self.log_flush()?;
        self.log.head = 1;
        self.log_resets += 1;
        self.unsettled.clear();
        self.in_log.clear();
        self.evict()
    }

    /// Logs a transaction and lets its writes wait; then, once the log
    /// is synced, does the whole-stripe writes its intents announce.
    fn commit(&mut self, (txn, whole, stripes): Group) -> Result<(), Error> {
        self.csum_pending.borrow_mut().clear();
        if txn.is_empty() {
            return Ok(());
        }
        if self.map_stale {
            self.write_map()?;
        }
        let record = txn.encode(self.log.seq, self.pool.id);
        let blocks = (record.len() / B) as u64;
        assert!(blocks < self.log.limit, "the log is smaller than one record");
        if self.log.head + blocks > self.log.limit {
            self.checkpoint()?;
        }
        self.log_write(self.log.head, &record)?;
        self.log.head += blocks;
        self.log.seq += 1;
        self.in_log.extend(stripes);
        self.hold(txn);
        if !whole.is_empty() {
            // What the whole-stripe writes put on the drives waits with
            // the rest: one log flush then covers every intent since
            // the last, where a flush for each would cost a request's
            // worth of time.
            let mut place = Txn::default();
            for w in whole {
                let all = vec![true; w.sh.width];
                self.store(&w.c, &w.sh, w.s, &w.st, &all, &all, 0..BPU, Some(&mut place));
                self.unsettled.insert((w.c.id, w.s));
                if !self.is_written(w.c.id, w.s) {
                    self.set_written(w.c.id, w.s);
                    let bitmap = self.bitmap_block(w.c.id);
                    for m in &w.c.members {
                        self.put(Some(&mut place), m.drive, bitmap_offset(*m), &bitmap);
                    }
                }
            }
            self.csum_pending.borrow_mut().clear();
            self.hold(place);
        }
        if self.waiting_bytes > WAITING_LIMIT {
            self.sync_log()?;
        }
        self.evict()
    }

    /// Stores units and checksums of a stripe without the log, for a
    /// rebuild or a slab move, whose targets nobody relies on until
    /// they are whole. The blocks wait with the others and reach the
    /// drives in long runs, each checksum block once however many
    /// stripes share it.
    fn store_soon(
        &mut self,
        c: &Chunk,
        sh: &Shape,
        s: u64,
        st: &Stripe,
        units: &[bool],
        csums: &[bool],
    ) -> Result<(), Error> {
        let mut blocks = Txn::default();
        self.store(c, sh, s, st, units, csums, 0..BPU, Some(&mut blocks));
        self.csum_pending.borrow_mut().clear();
        self.hold(blocks);
        if self.waiting_bytes > WAITING_LIMIT {
            self.sync_log()?;
        }
        Ok(())
    }

    /// Copies `member`'s slab of chunk `c` to where `there` has it,
    /// letting requests in between batches, then copies again what
    /// they changed, until the new slab is the old one's equal with
    /// nothing waiting and nothing in the log. No request is let in
    /// after that: the caller changes the map next.
    fn copy_slab(
        &mut self,
        c: &Chunk,
        there: &Chunk,
        sh: &Shape,
        member: usize,
    ) -> Result<u64, Error> {
        let new = there.members[member];
        let mut moved = 0;
        let mut stripes = self.written_stripes(c.id);
        let mut last = false;
        loop {
            for (i, &s) in stripes.iter().enumerate() {
                if i % self.batch() == 0 {
                    if !last {
                        self.breathe()?;
                    }
                    self.read_ahead_stripes(c, &stripes[i..stripes.len().min(i + self.batch())]);
                }
                if !self.is_written(c.id, s) {
                    continue;
                }
                let st = self.load(c, sh, s)?;
                let mut units = vec![false; sh.width];
                units[sh.slot(s, member)] = true;
                // The slab holds its own unit's checksums and a copy of
                // those of the next two members.
                let mut csums = vec![false; sh.width];
                for k in 0..sh.csum_copies() {
                    csums[sh.slot(s, (member + k) % sh.width)] = true;
                }
                self.store_soon(there, sh, s, &st, &units, &csums)?;
                moved += 1;
            }
            // What was held back is written now, and counts as changed.
            self.close_open()?;
            let dirty = std::mem::take(self.dirty.as_mut().expect("a copy is under way"));
            stripes = dirty
                .into_iter()
                .filter(|d| d.0 == c.id)
                .map(|d| d.1)
                .collect();
            stripes.sort_unstable();
            if stripes.is_empty() {
                break;
            }
            // From here on nothing is let in, so this ends.
            last = true;
        }
        // Records in the log name the old slab: none may be left to
        // replay once the map names the new one.
        self.checkpoint()?;
        let bitmap = self.bitmap_block(c.id);
        self.put(None, new.drive, bitmap_offset(new), &bitmap);
        self.flush_drives();
        // The map may name the new slab only if all of it is there.
        self.evict()?;
        Ok(moved)
    }

    /// Keeps a transaction's writes in memory until the log is durable
    /// up to here; reads see them meanwhile.
    fn hold(&mut self, txn: Txn) {
        for e in &txn.extents {
            for (i, blk) in e.data.chunks(B).enumerate() {
                self.waiting_blocks.insert((e.drive, e.off + (i * B) as u64), blk.to_vec());
            }
            self.waiting_bytes += e.data.len();
        }
        self.waiting.push(txn);
    }

    /// Makes the log durable and writes in place what was waiting on
    /// that. Must come before anything is written in place directly.
    /// Whether every copy of the log is on a fast drive.
    fn log_is_fast(&self) -> bool {
        let logs = self.pool.chunks.iter().filter(|c| c.kind == ChunkKind::Log);
        logs.flat_map(|c| &c.members).all(|m| self.pool.drives[m.drive as usize].fast)
    }

    /// Makes the log's records durable. What they describe may be
    /// written in place from then on, now or later.
    fn log_sync(&mut self) -> Result<(), Error> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        self.log_flush()?;
        self.waiting.clear();
        Ok(())
    }

    fn sync_log(&mut self) -> Result<(), Error> {
        self.log_sync()?;
        if self.waiting_blocks.is_empty() {
            return Ok(());
        }
        // Every waiting block goes to its drive once, as its newest
        // image, in the order of the drive and in runs as long as they
        // come: a batch of stripes is a few long writes per drive, not
        // one per unit and checksum block. A power cut part-way leaves
        // some blocks old and some new; the log's records and intents
        // put that right, as they would for writes done in turn.
        self.waiting_bytes = 0;
        let mut blocks: Vec<((DriveId, u64), Vec<u8>)> = self.waiting_blocks.drain().collect();
        blocks.sort_unstable_by_key(|b| b.0);
        let mut runs: Vec<(DriveId, u64, Vec<u8>)> = Vec::new();
        for ((drive, off), data) in blocks {
            match runs.last_mut() {
                Some((d, start, run))
                    if *d == drive && *start + run.len() as u64 == off && run.len() < APPLY_RUN =>
                {
                    run.extend_from_slice(&data)
                }
                _ => runs.push((drive, off, data)),
            }
        }
        self.write_many(runs.iter().map(|(d, off, run)| (*d, *off, &run[..])).collect());
        self.evict()
    }

    /// A read from the drive itself, or of a unit read ahead.
    fn fetch(&self, drive: DriveId, dev: &D, off: u64, buf: &mut [u8]) -> Result<(), crate::dev::IoError> {
        if buf.len() == SU {
            if let Some(unit) = self.ahead.borrow().get(&(drive, off)) {
                buf.copy_from_slice(unit);
                return Ok(());
            }
        }
        dev.read(off, buf)
    }

    /// Reads these stripe units ahead: each drive's in the order of the
    /// drive, neighbours in one read, and the drives at the same time
    /// if they can be. A run that cannot be read is left for whoever
    /// wants its units to read one by one.
    fn read_ahead(&self, mut units: Vec<(DriveId, u64)>) {
        if self.ahead.borrow().len() > AHEAD_UNITS {
            self.ahead.borrow_mut().clear();
        }
        units.retain(|&(d, _)| self.readable(d).is_some());
        units.retain(|u| !self.ahead.borrow().contains_key(u));
        if units.is_empty() {
            return;
        }
        units.sort_unstable();
        units.dedup();
        let mut runs: Vec<(DriveId, u64, Vec<u8>)> = Vec::new();
        for (drive, off) in units {
            match runs.last_mut() {
                Some((d, start, buf))
                    if *d == drive && *start + buf.len() as u64 == off && buf.len() < APPLY_RUN =>
                {
                    buf.resize(buf.len() + SU, 0)
                }
                _ => runs.push((drive, off, vec![0u8; SU])),
            }
        }
        let jobs: Vec<(DriveId, u64, &mut [u8])> =
            runs.iter_mut().map(|(d, off, buf)| (*d, *off, &mut buf[..])).collect();
        let ok = self.on_drives(jobs, |dev, off, buf| dev.read(off, buf).is_ok());
        let mut ahead = self.ahead.borrow_mut();
        for ((drive, start, buf), ok) in runs.iter().zip(ok) {
            if ok {
                for (i, unit) in buf.chunks(SU).enumerate() {
                    ahead.insert((*drive, start + (i * SU) as u64), unit.to_vec());
                }
            }
        }
    }

    /// Reads ahead every unit of these stripes of a chunk.
    fn read_ahead_stripes(&self, c: &Chunk, stripes: &[u64]) {
        self.ahead.borrow_mut().clear();
        let units = stripes
            .iter()
            .flat_map(|&s| c.members.iter().map(move |m| (m.drive, unit_offset(*m, s))))
            .collect();
        self.read_ahead(units);
    }

    /// Runs `job` on each of `jobs`: a drive, an offset and something
    /// to read into or write from. Jobs for one drive run in the order
    /// given; if the drives can be used at once, each drive's run on a
    /// thread of their own. Says which succeeded; a drive that is not
    /// there fails its jobs.
    fn on_drives<T: Send>(
        &self,
        jobs: Vec<(DriveId, u64, T)>,
        job: impl Fn(&D, u64, T) -> bool + Sync,
    ) -> Vec<bool> {
        let mut done = vec![false; jobs.len()];
        let mut by_drive: Vec<Vec<(usize, u64, T)>> = self.devs.iter().map(|_| Vec::new()).collect();
        let mut order = Vec::new();
        for (i, (drive, off, t)) in jobs.into_iter().enumerate() {
            order.push((drive, i));
            by_drive[drive as usize].push((i, off, t));
        }
        let busy = by_drive.iter().filter(|j| !j.is_empty()).count();
        let together = busy > 1 && self.devs.iter().flatten().all(|d| d.parallel());
        if together {
            let job = &job;
            let results: Vec<Vec<(usize, bool)>> = std::thread::scope(|scope| {
                let threads: Vec<_> = by_drive
                    .into_iter()
                    .zip(&self.devs)
                    .filter(|(jobs, _)| !jobs.is_empty())
                    .map(|(jobs, dev)| {
                        scope.spawn(move || {
                            jobs.into_iter()
                                .map(|(i, off, t)| (i, dev.as_ref().is_some_and(|dev| job(dev, off, t))))
                                .collect()
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().expect("a drive's thread")).collect()
            });
            for (i, ok) in results.into_iter().flatten() {
                done[i] = ok;
            }
        } else {
            // In the order given, as the tests that count operations
            // expect.
            let mut by_drive: Vec<std::collections::VecDeque<(usize, u64, T)>> =
                by_drive.into_iter().map(Into::into).collect();
            for (drive, _) in order {
                let (i, off, t) = by_drive[drive as usize].pop_front().expect("one job each");
                done[i] = self.devs[drive as usize].as_ref().is_some_and(|dev| job(dev, off, t));
            }
        }
        done
    }

    /// Writes to several drives, at once if they can be. A drive that
    /// refuses is noted as one to give up. Says which writes are on
    /// their drives.
    fn write_many(&self, writes: Vec<(DriveId, u64, &[u8])>) -> Vec<bool> {
        self.ahead.borrow_mut().clear();
        let ok = self.on_drives(writes.clone(), |dev, off, data| dev.write(off, data).is_ok());
        for (&(drive, off, data), &ok) in writes.iter().zip(&ok) {
            if ok {
                self.remember(drive, off, data);
            } else if self.writable(drive).is_some() {
                self.sick.borrow_mut().push(drive);
            }
        }
        ok
    }

    /// Flushes these drives, at once if they can be; as `write_many`
    /// for one that refuses.
    fn flush_many(&self, drives: Vec<DriveId>) -> Vec<bool> {
        let jobs = drives.iter().map(|&d| (d, 0, ())).collect();
        let ok = self.on_drives(jobs, |dev, _, ()| dev.flush().is_ok());
        for (&drive, &ok) in drives.iter().zip(&ok) {
            if !ok && self.writable(drive).is_some() {
                self.sick.borrow_mut().push(drive);
            }
        }
        ok
    }

    /// Writes to a drive, if it is there. A drive that refuses is noted
    /// as one to give up; whether the write is on the drive is the
    /// answer.
    fn dw(&self, drive: DriveId, off: u64, data: &[u8]) -> bool {
        let Some(dev) = self.writable(drive) else { return false };
        self.ahead.borrow_mut().clear();
        if dev.write(off, data).is_err() {
            self.sick.borrow_mut().push(drive);
            return false;
        }
        self.remember(drive, off, data);
        true
    }

    fn flush_drives(&self) {
        let there = (0..self.devs.len() as DriveId).filter(|&d| self.writable(d).is_some());
        self.flush_many(there.collect());
    }

    /// Gives up every drive that has refused a write or a flush: what
    /// it holds can no longer be relied on, and the pool carries on
    /// without it. If that would leave more drives without their data
    /// than parity covers, the drive stays and the error is the
    /// caller's: nothing more can be promised.
    fn evict(&mut self) -> Result<(), Error> {
        if self.evicting {
            return Ok(());
        }
        self.evicting = true;
        let mut result = Ok(());
        loop {
            let Some(drive) = self.sick.borrow_mut().pop() else { break };
            if self.devs[drive as usize].is_none() {
                continue;
            }
            let without = self
                .pool
                .drives
                .iter()
                .filter(|d| d.state.lacking() || d.id == drive)
                .count();
            if without > self.pool.policy.parity as usize {
                result = Err(Error::Io);
                continue;
            }
            self.fail_drive(drive);
            self.evicted += 1;
        }
        self.evicting = false;
        result
    }

    /// Keeps the checksum blocks held in memory in step with a write
    /// to their drive.
    fn remember(&self, drive: DriveId, off: u64, data: &[u8]) {
        let mut cache = self.csum_cache.borrow_mut();
        if cache.is_empty() {
            return;
        }
        for (i, blk) in data.chunks(B).enumerate() {
            if let Some(known) = cache.get_mut(&(drive, off + (i * B) as u64)) {
                known.copy_from_slice(blk);
            }
        }
    }

    /// Forgets the checksum blocks held in memory: before anything that
    /// must see the drives as they are, or that writes around `place`.
    fn forget_csums(&self) {
        self.csum_cache.borrow_mut().clear();
    }

    /// A drive read that sees the writes still waiting for the log.
    fn rd(&self, drive: DriveId, dev: &D, off: u64, buf: &mut [u8]) -> Result<(), crate::dev::IoError> {
        if self.waiting_blocks.is_empty() {
            return self.fetch(drive, dev, off, buf);
        }
        let at = |i: usize| (drive, off + (i * B) as u64);
        let n = buf.len() / B;
        if !(0..n).all(|i| self.waiting_blocks.contains_key(&at(i))) {
            self.fetch(drive, dev, off, buf)?;
        }
        for (i, blk) in buf.chunks_mut(B).enumerate() {
            if let Some(w) = self.waiting_blocks.get(&at(i)) {
                blk.copy_from_slice(w);
            }
        }
        Ok(())
    }

    /// Makes every acknowledged write durable.
    pub fn flush(&mut self) -> Result<(), Error> {
        self.close_open()?;
        if !self.unsettled.is_empty() {
            return self.checkpoint();
        }
        if self.log_is_fast() {
            // The records are safe on drives that sync at once. Their
            // blocks stay waiting and go to the slow drives when
            // enough have gathered, sorted and in long runs: a flush
            // costs the slow drives nothing.
            self.log_sync()?;
            return self.evict();
        }
        self.sync_log()
    }

    /// Writes everything in place and empties the log, as before the
    /// array is put away.
    pub fn put_away(&mut self) -> Result<(), Error> {
        self.close_open()?;
        self.checkpoint()
    }

    /// Does again every logged write in the log, in order, and returns
    /// the stripes its intents name, to be settled once the bitmaps are
    /// read. A record that reached any copy whole is replayed.
    fn replay(&mut self) -> Result<Vec<(ChunkId, u64)>, Error> {
        let mut blk = vec![0u8; B];
        let tail = (0..LOG_COPIES)
            .filter_map(|copy| {
                self.log_read(copy, 0, &mut blk).then(|| parse_super(&blk, self.pool.id))?
            })
            .max()
            .ok_or(Error::Io)?;
        let area = self.log.chunks.len() as u64 * SLAB_BLOCKS;
        self.log.seq = tail;
        let mut intents: Vec<(ChunkId, u64)> = Vec::new();
        let mut at = 1;
        'records: while at < area {
            for copy in 0..LOG_COPIES {
                if !self.log_read(copy, at, &mut blk) {
                    continue;
                }
                let Some(header) = parse_header(&blk, self.pool.id) else { continue };
                let blocks = header.payload_blocks as u64;
                if header.seq != self.log.seq || at + 1 + blocks > area {
                    continue;
                }
                let mut payload = vec![0u8; blocks as usize * B];
                if !self.log_read(copy, at + 1, &mut payload) {
                    continue;
                }
                let Some(txn) = header.decode(&payload) else { continue };
                self.apply(&txn);
                for i in txn.intents {
                    if !intents.contains(&i) {
                        intents.push(i);
                    }
                }
                at += 1 + blocks;
                self.log.seq += 1;
                continue 'records;
            }
            break;
        }
        self.log.head = at;
        Ok(intents)
    }

    /// Makes a stripe that may be half written consistent: its data as
    /// the drives hold it, parity and checksums to match. A data block
    /// that cannot be read becomes zeros.
    fn settle(&mut self, chunk: ChunkId, stripe: u64) {
        let Some(c) = self.pool.chunks.get(chunk as usize).cloned() else { return };
        let Some(sh) = Shape::of(&c) else { return };
        if stripe >= units_per_slab() {
            return;
        }
        let mut st = Stripe::zeroed(sh.width);
        for slot in 0..sh.data() {
            let at = c.members[sh.member(stripe, slot)];
            let Some(dev) = self.readable(at.drive) else { continue };
            let off = unit_offset(at, stripe);
            let unit = &mut st.units[slot];
            if self.rd(at.drive, dev, off, unit).is_err() {
                for (b, blk) in unit.chunks_mut(B).enumerate() {
                    if self.rd(at.drive, dev, off + (b * B) as u64, blk).is_err() {
                        blk.fill(0);
                    }
                }
            }
        }
        st.compute_parity(&sh);
        let all = vec![true; sh.width];
        self.store(&c, &sh, stripe, &st, &all, &all, 0..BPU, None);
        self.set_written(chunk, stripe);
        let bitmap = self.bitmap_block(chunk);
        for m in &c.members {
            self.put(None, m.drive, bitmap_offset(*m), &bitmap);
        }
    }

    // ---- which stripes are written ----

    /// A chunk's bitmap block.
    fn bitmap_block(&self, chunk: ChunkId) -> Vec<u8> {
        let mut blk = vec![0u8; B];
        for (i, w) in self.written[chunk as usize].iter().enumerate() {
            blk[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        blk[B - 12..B - 4].copy_from_slice(&self.pool.id.to_le_bytes());
        let crc = crc32c(&blk[..B - 4]);
        blk[B - 4..].copy_from_slice(&crc.to_le_bytes());
        blk
    }

    /// Reads every data chunk's bitmap from the first member that has a
    /// good copy. A chunk with none has never been written.
    fn load_bitmaps(&mut self) {
        let mut blk = vec![0u8; B];
        for id in self.data_chunks() {
            for m in self.pool.chunks[id as usize].members.clone() {
                let Some(dev) = self.readable(m.drive) else { continue };
                if dev.read(bitmap_offset(m), &mut blk).is_err()
                    || blk[B - 4..] != crc32c(&blk[..B - 4]).to_le_bytes()
                    || blk[B - 12..B - 4] != self.pool.id.to_le_bytes()
                {
                    continue;
                }
                for (i, w) in self.written[id as usize].iter_mut().enumerate() {
                    *w = u64::from_le_bytes(blk[i * 8..i * 8 + 8].try_into().unwrap());
                }
                break;
            }
        }
    }

    /// One drive write: into the transaction if there is one, else in
    /// place now. Nothing for a drive that is gone.
    fn put(&self, txn: Option<&mut Txn>, drive: DriveId, off: u64, data: &[u8]) {
        if self.writable(drive).is_none() {
            return;
        }
        match txn {
            Some(t) => t.put(drive, off, data),
            None => {
                debug_assert!(self.waiting_blocks.is_empty(), "written in place ahead of the log");
                self.dw(drive, off, data);
            }
        }
    }

    // ---- checksums ----

    fn read_csum_copy(&self, c: &Chunk, sh: &Shape, member: usize, s: u64, copy: usize) -> Option<Csums> {
        let holder = c.members[sh.csum_holder(member, copy)];
        let (off, range) = csum_place(holder, copy, s);
        let blk = self.csum_block(holder.drive, self.readable(holder.drive)?, off)?;
        let bytes = &blk[range];
        Some(std::array::from_fn(|b| u32::from_le_bytes(bytes[b * 4..b * 4 + 4].try_into().unwrap())))
    }

    /// Every copy of a member's checksums for a stripe, own copy first.
    /// A checksum block: as a waiting write will leave it, else as
    /// kept in memory, else from the drive and kept from now on.
    fn csum_block(&self, drive: DriveId, dev: &D, off: u64) -> Option<[u8; B]> {
        let key = (drive, off);
        let mut blk = [0u8; B];
        let known = self.csum_cache.borrow().get(&key).cloned();
        if self.waiting_blocks.contains_key(&key) {
            self.rd(drive, dev, off, &mut blk).ok()?;
        } else if let Some(known) = known {
            blk.copy_from_slice(&known);
        } else {
            dev.read(off, &mut blk).ok()?;
            let mut cache = self.csum_cache.borrow_mut();
            if cache.len() >= CSUM_CACHE_BLOCKS {
                cache.clear();
            }
            cache.insert(key, blk.to_vec());
        }
        Some(blk)
    }

    fn csum_copies(&self, c: &Chunk, sh: &Shape, member: usize, s: u64) -> Vec<Option<Csums>> {
        (0..sh.csum_copies()).map(|k| self.read_csum_copy(c, sh, member, s, k)).collect()
    }

    /// Writes a unit's checksums to every copy whose drive is there.
    fn write_csums(
        &self,
        c: &Chunk,
        sh: &Shape,
        member: usize,
        s: u64,
        vals: &Csums,
        mut txn: Option<&mut Txn>,
    ) {
        for copy in 0..sh.csum_copies() {
            let holder = c.members[sh.csum_holder(member, copy)];
            let Some(dev) = self.writable(holder.drive) else { continue };
            let (off, range) = csum_place(holder, copy, s);
            let mut blk = [0u8; B];
            let key = (holder.drive, off);
            let pending = txn.as_ref().and_then(|_| self.csum_pending.borrow().get(&key).cloned());
            if let Some(pending) = pending {
                blk.copy_from_slice(&pending);
            } else if let Some(known) = self.csum_block(holder.drive, dev, off) {
                blk = known;
            }
            // Else it is unreadable, and is rewritten with only this
            // unit's entries; its other units then lean on their other
            // copies until scrub rewrites them.
            for (b, v) in vals.iter().enumerate() {
                blk[range.start + b * 4..range.start + b * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            if txn.is_some() {
                self.csum_pending.borrow_mut().insert(key, blk.to_vec());
            }
            self.put(txn.as_deref_mut(), holder.drive, off, &blk);
        }
    }

    // ---- stripes ----

    /// Writes the chosen units of a stripe, and the chosen units'
    /// checksums, to the drives that are there.
    #[allow(clippy::too_many_arguments)]
    fn store(
        &self,
        c: &Chunk,
        sh: &Shape,
        s: u64,
        st: &Stripe,
        units: &[bool],
        csums: &[bool],
        rows: std::ops::Range<usize>,
        mut txn: Option<&mut Txn>,
    ) {
        for slot in 0..sh.width {
            let member = sh.member(s, slot);
            let at = c.members[member];
            if units[slot] {
                let bytes = rows.start * B..rows.end * B;
                let off = unit_offset(at, s) + bytes.start as u64;
                self.put(txn.as_deref_mut(), at.drive, off, &st.units[slot][bytes]);
            }
            if csums[slot] {
                self.write_csums(c, sh, member, s, &csums_of(&st.units[slot]), txn.as_deref_mut());
            }
        }
    }

    /// Reads a whole written stripe, verifies every block, restores what
    /// is bad or missing from parity, and writes the repairs back.
    fn load(&mut self, c: &Chunk, sh: &Shape, s: u64) -> Result<Stripe, Error> {
        let w = sh.width;
        let lost = Error::DataLoss { chunk: c.id, stripe: s };
        let mut st = Stripe::zeroed(w);
        let mut seen = vec![[Seen::Good; BPU]; w];
        let mut expect = Vec::with_capacity(w);
        let mut present = vec![false; w];
        let mut fix_unit = vec![false; w];
        let mut fix_csum = vec![false; w];
        let mut stale_csums = 0;
        // All of the stripe's drives at once, where they can be.
        self.read_ahead(c.members.iter().map(|m| (m.drive, unit_offset(*m, s))).collect());

        for slot in 0..w {
            let member = sh.member(s, slot);
            let at = c.members[member];
            let copies = self.csum_copies(c, sh, member, s);
            expect.push(expected(&copies));
            let Some(dev) = self.readable(at.drive) else {
                seen[slot] = [Seen::Missing; BPU];
                continue;
            };
            present[slot] = true;
            let off = unit_offset(at, s);
            let unit = &mut st.units[slot];
            let whole = self.rd(at.drive, dev, off, unit).is_ok();
            for b in 0..BPU {
                let blk = &mut unit[b * B..(b + 1) * B];
                // After a failed read, find which sectors are bad.
                if !whole && self.rd(at.drive, dev, off + (b * B) as u64, blk).is_err() {
                    blk.fill(0);
                    seen[slot][b] = Seen::Missing;
                    continue;
                }
                let crc = crc32c(blk);
                if !expect[slot][b].accepts(crc) {
                    seen[slot][b] = Seen::Suspect;
                } else if copies.iter().flatten().any(|v| v[b] != crc) {
                    // The block is right; a copy of its checksum is not.
                    fix_csum[slot] = true;
                    stale_csums += 1;
                }
            }
        }
        self.stats.csum_repaired += stale_csums;

        for b in 0..BPU {
            let range = b * B..(b + 1) * B;
            let bad: Vec<usize> = (0..w).filter(|&slot| seen[slot][b] != Seen::Good).collect();
            if bad.is_empty() {
                continue;
            }
            let mut row: Vec<Option<Vec<u8>>> = (0..w)
                .map(|slot| (seen[slot][b] == Seen::Good).then(|| st.units[slot][range.clone()].to_vec()))
                .collect();
            parity::recover(sh.data(), sh.parity, &mut row).map_err(|_| lost)?;
            for slot in bad {
                let restored = row[slot].take().unwrap();
                let on_disk = &mut st.units[slot][range.clone()];
                if seen[slot][b] == Seen::Suspect && *on_disk == restored[..] {
                    // Parity vouches for the block: the checksum was wrong.
                    fix_csum[slot] = true;
                    self.stats.csum_repaired += 1;
                    continue;
                }
                if !expect[slot][b].accepts(crc32c(&restored)) {
                    return Err(lost);
                }
                on_disk.copy_from_slice(&restored);
                if present[slot] {
                    fix_unit[slot] = true;
                    if slot < sh.data() {
                        self.stats.data_repaired += 1;
                    } else {
                        self.stats.parity_repaired += 1;
                    }
                }
            }
        }
        if fix_unit.iter().chain(&fix_csum).any(|&f| f) {
            self.sync_log()?;
            let csums: Vec<bool> = (0..w).map(|i| fix_unit[i] || fix_csum[i]).collect();
            self.store(c, sh, s, &st, &fix_unit, &csums, 0..BPU, None);
        }
        Ok(st)
    }

    /// One data unit, if it can be read and passes its checksums.
    fn read_unit(&self, c: &Chunk, sh: &Shape, s: u64, slot: usize) -> Option<Vec<u8>> {
        let member = sh.member(s, slot);
        let at = c.members[member];
        let mut unit = vec![0u8; SU];
        // Through `rd`: the checksums below are read that way too, and
        // both must show writes that are still waiting.
        self.rd(at.drive, self.readable(at.drive)?, unit_offset(at, s), &mut unit).ok()?;
        let expect = expected(&self.csum_copies(c, sh, member, s));
        let sums = csums_of(&unit);
        (0..BPU).all(|b| expect[b].accepts(sums[b])).then_some(unit)
    }

    fn chunk(&self, id: ChunkId) -> (Chunk, Shape) {
        let c = self.pool.chunks[id as usize].clone();
        let sh = Shape::of(&c).expect("the address map holds only data chunks");
        (c, sh)
    }

    // ---- the block device ----

    pub fn read(&mut self, mut off: u64, mut buf: &mut [u8]) -> Result<(), Error> {
        self.check(off, buf.len())?;
        // The units the request needs, read ahead: neighbours on a
        // drive in one read, and the drives at once where they can be.
        let mut units = Vec::new();
        let (mut at, mut left) = (off, buf.len() as u64);
        while left > 0 {
            let (id, coff, here) = self.map.locate(at).ok_or(Error::OutOfRange)?;
            let (c, sh) = self.chunk(id);
            let sb = sh.stripe_bytes();
            let (s, within) = (coff / sb, coff % sb);
            let n = left.min(sb - within).min(here);
            if self.is_written(id, s) {
                for slot in within / STRIPE_UNIT..(within + n).div_ceil(STRIPE_UNIT) {
                    let m = c.members[sh.member(s, slot as usize)];
                    units.push((m.drive, unit_offset(m, s)));
                }
            }
            at += n;
            left -= n;
        }
        if units.len() > 1 {
            self.read_ahead(units);
        }
        while !buf.is_empty() {
            let (id, coff, here) = self.map.locate(off).ok_or(Error::OutOfRange)?;
            let (c, sh) = self.chunk(id);
            let sb = sh.stripe_bytes();
            let (s, within) = (coff / sb, (coff % sb) as usize);
            let n = (buf.len().min(sb as usize - within) as u64).min(here) as usize;
            let (out, rest) = buf.split_at_mut(n);
            if !self.is_written(id, s) {
                out.fill(0);
            } else {
                let mut whole: Option<Stripe> = None;
                let mut pos = within;
                let mut out = &mut *out;
                while !out.is_empty() {
                    let (slot, uo) = (pos / SU, pos % SU);
                    let l = out.len().min(SU - uo);
                    let (dst, more) = out.split_at_mut(l);
                    if whole.is_none() {
                        match self.read_unit(&c, &sh, s, slot) {
                            Some(unit) => dst.copy_from_slice(&unit[uo..uo + l]),
                            None => whole = Some(self.load(&c, &sh, s)?),
                        }
                    }
                    if let Some(st) = &whole {
                        dst.copy_from_slice(&st.units[slot][uo..uo + l]);
                    }
                    pos += l;
                    out = more;
                }
            }
            // What has been written to the stripe and is held back.
            if let Some(part) = self.open.get(&(id, s)) {
                for (b, blk) in out.chunks_mut(B).enumerate() {
                    let at = within + b * B;
                    if part.have[at / B] {
                        blk.copy_from_slice(&part.data[at..at + B]);
                    }
                }
            }
            off += n as u64;
            buf = rest;
        }
        Ok(())
    }

    pub fn write(&mut self, mut off: u64, mut data: &[u8]) -> Result<(), Error> {
        self.check(off, data.len())?;
        let mut group = Group::default();
        let prepared = (|| {
            while !data.is_empty() {
                let (id, coff, here) = self.map.locate(off).ok_or(Error::OutOfRange)?;
                let (c, sh) = self.chunk(id);
                let sb = sh.stripe_bytes();
                let (s, within) = (coff / sb, (coff % sb) as usize);
                let n = (data.len().min(sb as usize - within) as u64).min(here) as usize;
                if group.0.len() + 5 * sh.width > MAX_EXTENTS {
                    // Committed before the next stripe is prepared, so
                    // that it builds on what this group left.
                    self.commit(std::mem::take(&mut group))?;
                }
                // A part of a stripe waits for the rest. If this is the
                // rest, the stripe is written as one.
                let mut whole: Option<Vec<u8>> = None;
                if n == sb as usize {
                    self.open.remove(&(id, s));
                } else {
                    let part = self.open.entry((id, s)).or_insert_with(|| Partial::new(sb as usize));
                    part.put(within, &data[..n]);
                    if part.missing > 0 {
                        off += n as u64;
                        data = &data[n..];
                        continue;
                    }
                    whole = self.open.remove(&(id, s)).map(|p| p.data);
                }
                let (piece, within) = match &whole {
                    Some(all) => (&all[..], 0),
                    None => (&data[..n], within),
                };
                let healthy = c.members.iter().all(|m| self.readable(m.drive).is_some());
                if piece.len() == sb as usize && healthy && !self.in_log.contains(&(id, s)) {
                    // The whole stripe, every drive there: straight to
                    // the drives once the intent is logged.
                    let mut st = Stripe::zeroed(sh.width);
                    for (unit, src) in st.units.iter_mut().zip(piece.chunks(SU)) {
                        unit.copy_from_slice(src);
                    }
                    st.compute_parity(&sh);
                    self.touch(id, s);
                    let (txn, whole, _) = &mut group;
                    txn.intent(id, s);
                    whole.push(Whole { c, sh, s, st });
                } else {
                    let (txn, _, stripes) = &mut group;
                    self.prepare_logged(&c, &sh, s, within, piece, txn)?;
                    stripes.push((id, s));
                }
                off += n as u64;
                data = &data[n..];
            }
            Ok(())
        })();
        if prepared.is_err() {
            self.csum_pending.borrow_mut().clear();
        }
        prepared?;
        self.commit(group)?;
        if self.open.len() > OPEN_STRIPES {
            self.close_open()?;
        }
        Ok(())
    }

    /// Gives the log every stripe written in part and held back: the
    /// rest of them is not coming, or something needs the array to be
    /// all there is.
    fn close_open(&mut self) -> Result<(), Error> {
        while let Some(((id, s), part)) = self.open.pop_first() {
            let (c, sh) = self.chunk(id);
            // A transaction for each run: a second run of one stripe
            // builds on what the first left.
            for (within, data) in part.runs() {
                let mut group = Group::default();
                let prepared = self.prepare_logged(&c, &sh, s, within, data, &mut group.0);
                if prepared.is_err() {
                    self.csum_pending.borrow_mut().clear();
                }
                prepared?;
                group.2.push((id, s));
                self.commit(group)?;
            }
        }
        Ok(())
    }

    /// Puts a write to part of a stripe, or to a stripe with a drive
    /// missing, into a transaction.
    fn prepare_logged(
        &mut self,
        c: &Chunk,
        sh: &Shape,
        s: u64,
        within: usize,
        data: &[u8],
        txn: &mut Txn,
    ) -> Result<(), Error> {
        if self.unsettled.contains(&(c.id, s)) {
            // A record of this write replayed after a power cut would
            // assume the stripe's in-place data had all arrived.
            self.checkpoint()?;
        }
        self.touch(c.id, s);
        // A first write lays down the whole stripe, zeros included, so
        // that the drives hold what the checksums describe.
        let fresh = !self.is_written(c.id, s);
        let mut st = if fresh {
            let there = c.members.iter().filter(|m| self.writable(m.drive).is_some()).count();
            if sh.width - there > sh.parity {
                return Err(Error::DataLoss { chunk: c.id, stripe: s });
            }
            Stripe::zeroed(sh.width)
        } else {
            self.load(c, sh, s)?
        };
        let mut touched = vec![fresh; sh.width];
        // The block rows that change, in any unit: only those are
        // logged, for the data units touched and for parity.
        let (mut lo, mut hi) = if fresh { (0, BPU) } else { (BPU, 0) };
        let mut pos = within;
        let mut src = data;
        while !src.is_empty() {
            let (slot, uo) = (pos / SU, pos % SU);
            let l = src.len().min(SU - uo);
            (lo, hi) = (lo.min(uo / B), hi.max((uo + l).div_ceil(B)));
            st.units[slot][uo..uo + l].copy_from_slice(&src[..l]);
            touched[slot] = true;
            pos += l;
            src = &src[l..];
        }
        st.compute_parity(sh);
        for t in &mut touched[sh.data()..] {
            *t = true;
        }
        self.store(c, sh, s, &st, &touched, &touched, lo..hi, Some(txn));
        if fresh {
            // The bit is set now so that the image holds it, along with
            // those of earlier stripes of this request. Records replay
            // in order, so an image never claims a stripe whose own
            // record is missing.
            self.set_written(c.id, s);
            let bitmap = self.bitmap_block(c.id);
            for m in &c.members {
                self.put(Some(txn), m.drive, bitmap_offset(*m), &bitmap);
            }
        }
        Ok(())
    }

    /// Forgets what the range held: every stripe that lies wholly inside
    /// it becomes unwritten and reads as zeros from now on. Parts of
    /// stripes at the ends are left as they are, which a discard may do.
    /// Returns the stripes forgotten. Like a write, it is durable once a
    /// flush has returned.
    pub fn discard(&mut self, mut off: u64, mut len: u64) -> Result<u64, Error> {
        if !off.is_multiple_of(BLOCK) || !len.is_multiple_of(BLOCK) {
            return Err(Error::Unaligned);
        }
        if off.checked_add(len).is_none_or(|end| end > self.size()) {
            return Err(Error::OutOfRange);
        }
        let mut forgotten = 0;
        let mut group = Group::default();
        while len > 0 {
            let (id, coff, here) = self.map.locate(off).ok_or(Error::OutOfRange)?;
            let (c, sh) = self.chunk(id);
            let sb = sh.stripe_bytes();
            let n = len.min(here);
            let mut changed = false;
            for s in coff.div_ceil(sb)..(coff + n) / sb {
                self.open.remove(&(id, s));
                if !self.is_written(id, s) {
                    continue;
                }
                // If the stripe was written whole since the last flush,
                // a power cut before the next one may bring it back as
                // written, settled: one of the things it has held.
                self.clear_written(id, s);
                self.touch(id, s);
                changed = true;
                forgotten += 1;
            }
            if changed {
                if group.0.len() + sh.width > MAX_EXTENTS {
                    self.commit(std::mem::take(&mut group))?;
                }
                let bitmap = self.bitmap_block(id);
                for m in &c.members {
                    self.put(Some(&mut group.0), m.drive, bitmap_offset(*m), &bitmap);
                }
            }
            off += n;
            len -= n;
        }
        self.commit(group)?;
        Ok(forgotten)
    }

    // ---- maintenance ----

    /// Moves one slab of a chunk to a free slab on drive `to`: the
    /// primitive under adding, removing and rebalancing drives. Returns
    /// the stripes copied.
    ///
    /// The new slab is written in full, from stripes read and verified
    /// through the chunk as it is (so the old slab's drive may be gone
    /// or failing), and made durable. Only then does the pool map name
    /// it. A power cut before that leaves the old map and an unused
    /// slab; after it, the move is done.
    pub fn move_slab(&mut self, chunk: ChunkId, member: usize, to: DriveId) -> Result<u64, Error> {
        self.close_open()?;
        self.checkpoint()?;
        self.forget_csums();
        let c = self.pool.chunks.get(chunk as usize).cloned();
        let Some((c, sh)) = c.and_then(|c| Shape::of(&c).map(|sh| (c, sh))) else {
            return Err(Error::CannotMove);
        };
        let new = self.pool.move_target(chunk, member, to).map_err(|_| Error::CannotMove)?;
        let Some(dev) = self.readable(to) else {
            return Err(Error::CannotMove);
        };
        // Whatever the slab held before must not pass for checksums or
        // a bitmap.
        let head = vec![0u8; (SLAB_HEADER + CSUM_REGION) as usize];
        let _ = dev;
        self.dw(to, slab_offset(new), &head);
        self.forget_csums();

        let mut there = c.clone();
        there.members[member] = new;
        self.dirty = Some(HashSet::new());
        let moved = self.copy_slab(&c, &there, &sh, member);
        self.dirty = None;
        let moved = moved?;
        if self.writable(to).is_none() {
            // It refused a write and has been given up.
            return Err(Error::Io);
        }

        let (old, _) = self.pool.move_member(chunk, member, to).map_err(|_| Error::CannotMove)?;
        self.write_map()?;
        // The old slab is free now; its bitmap must not speak for
        // whichever chunk takes it next.
        self.put(None, old.drive, bitmap_offset(old), &vec![0u8; B]);
        Ok(moved)
    }

    /// The drive of the pool that `dev` is, if it is one the pool
    /// still counts on.
    pub fn member(&self, dev: &D) -> Option<DriveId> {
        let mut blk = vec![0u8; B];
        let sb = [0, tail_super(dev.size())].into_iter().find_map(|off| {
            dev.read(off, &mut blk).ok()?;
            Superblock::parse(&blk)
        })?;
        let d = self.pool.drives.get(sb.index as usize)?;
        (sb.pool == self.pool.id && d.uuid == sb.uuid && !d.state.gone())
            .then_some(sb.index)
    }

    /// Takes a new, empty drive into the pool. What it held is gone.
    /// The pool is no larger for it until `rebalance` has made room.
    ///
    /// The drive is the pool's once a pool map that lists it is on the
    /// drives; a power cut before that leaves a drive the pool does not
    /// know.
    pub fn add(&mut self, dev: D) -> Result<DriveId, Error> {
        self.add_as(dev, false)
    }

    /// As `add`, saying whether the drive is a fast one: the log moves
    /// to fast drives once there are enough of them for all of it.
    pub fn add_as(&mut self, dev: D, fast: bool) -> Result<DriveId, Error> {
        self.checkpoint()?;
        let id = self.pool.drives.len() as DriveId;
        let uuid = drive_uuid(self.pool.id, id, self.pool.generation + 1);
        let mut pool = self.pool.clone();
        if pool.add_drive(dev.size(), uuid) != Ok(id) {
            return Err(Error::CannotAdd);
        }
        pool.drives[id as usize].fast = fast;
        let sb = Superblock { pool: pool.id, uuid, index: id }.encode();
        dev.write(0, &sb).map_err(|_| Error::Io)?;
        dev.write(tail_super(dev.size()), &sb).map_err(|_| Error::Io)?;
        // A map that lists the drive must find it saying who it is.
        dev.flush().map_err(|_| Error::Io)?;
        self.pool = pool;
        self.devs.push(Some(dev));
        self.write_map()?;
        Ok(id)
    }

    /// Spreads free space evenly over the drives, one slab move at a
    /// time, then makes chunks of it, which the device grows by.
    /// Returns the slabs moved and the chunks made; `each` is told
    /// after every move how many are done.
    ///
    /// Every move and the growth are each all-or-nothing across a power
    /// cut, and a rebalance that was cut short carries on when asked
    /// again.
    pub fn rebalance(&mut self, mut each: impl FnMut(u64)) -> Result<(u64, u64, u64), Error> {
        // The log first, while the fast drives have the room.
        while let Some(step) = self.pool.log_step() {
            match step {
                Step::Log(chunk, member, to) => self.move_log(chunk, member, to)?,
                Step::Move(chunk, member, to) => {
                    self.move_slab(chunk, member, to)?;
                }
                _ => unreachable!("the log moves by these two"),
            }
        }
        let mut moves = 0;
        while let Some((chunk, member, to)) = self.pool.level_move() {
            self.move_slab(chunk, member, to)?;
            moves += 1;
            each(moves);
        }
        let widened = self.widen()?;
        Ok((moves, widened, self.grow()?))
    }

    /// Repacks narrow chunks into wider ones while wider ones can be
    /// made of the free slabs, which they can once a drive has been
    /// added and free space levelled. The device keeps its size and
    /// every address its data; the room gained is free slabs and
    /// spare pieces, for `grow`. Returns the wide chunks filled.
    ///
    /// Each chunk is all-or-nothing across a power cut: it is no part
    /// of the device until a map says so.
    pub fn widen(&mut self) -> Result<u64, Error> {
        self.close_open()?;
        let mut made = 0;
        loop {
            self.checkpoint()?;
            let Some((new, from)) = self.pool.widen_step() else { break };
            if let Err(e) = self.repack(new, &from) {
                let _ = self.pool.free_chunk(new);
                return Err(e);
            }
            made += 1;
        }
        Ok(made)
    }

    /// Whether any stripe that holds part of these addresses has been
    /// written.
    fn any_written(&self, mut off: u64, mut len: u64) -> bool {
        while len > 0 {
            let Some((id, coff, here)) = self.map.locate(off) else { return false };
            let sb = Shape::of(&self.pool.chunks[id as usize]).expect("a data chunk").stripe_bytes();
            let n = len.min(here);
            if (coff / sb..(coff + n).div_ceil(sb)).any(|s| self.is_written(id, s)) {
                return true;
            }
            off += n;
            len -= n;
        }
        false
    }

    /// Fills the spare chunk `new` with the data of the table entries
    /// `from`, piece for piece, then has the table name it instead and
    /// gives up the chunks that are left with nothing.
    fn repack(&mut self, new: ChunkId, from: &[usize]) -> Result<(), Error> {
        let (c, sh) = self.chunk(new);
        self.written.resize(self.pool.chunks.len(), vec![0u64; BITMAP_WORDS]);
        self.written[new as usize].fill(0);
        self.forget_csums();
        self.dirty = Some(HashSet::new());
        let filled = self.fill_chunk(&c, &sh, from);
        self.dirty = None;
        if filled.is_err() || c.members.iter().any(|m| self.writable(m.drive).is_none()) {
            // Or one of its drives refused a write and has been given
            // up.
            self.written[new as usize].fill(0);
            return Err(filled.err().unwrap_or(Error::Io));
        }
        for id in self.pool.switch(new, from) {
            self.written[id as usize].fill(0);
        }
        self.map = AddrMap::new(&self.pool);
        self.write_map()
    }

    /// Fills the spare chunk `c` with the data of the table entries
    /// `from`, letting requests in between batches, then copies again
    /// what they changed, until it holds what they hold with nothing
    /// waiting and nothing in the log. No request is let in after
    /// that: the caller changes the table next.
    fn fill_chunk(&mut self, c: &Chunk, sh: &Shape, from: &[usize]) -> Result<(), Error> {
        let (p, sb) = (crate::layout::slab_payload(), sh.stripe_bytes());
        // Where each source piece goes in the new chunk.
        let place: HashMap<(ChunkId, u16), u64> = from
            .iter()
            .enumerate()
            .map(|(j, &i)| (self.pool.table[i], j as u64))
            .collect();
        let all = vec![true; sh.width];
        let mut stripes: Vec<u64> = (0..units_per_slab()).collect();
        let mut last = false;
        loop {
            let size = self.batch() as u64;
            for batch in stripes.chunk_by(|a, b| a + 1 == *b && b % size != 0) {
                if !last {
                    self.breathe()?;
                }
                let (s, n) = (batch[0], batch.len() as u64);
                let mut data = vec![0u8; (n * sb) as usize];
                let mut any = vec![false; n as usize];
                let (mut at, end) = (s * sb, (s + n) * sb);
                while at < end {
                    let len = (end - at).min(p - at % p);
                    if let Some(&i) = from.get((at / p) as usize) {
                        let dev = i as u64 * p + at % p;
                        let mut q = at;
                        while q < at + len {
                            let l = (at + len - q).min(sb - q % sb);
                            if self.any_written(dev + (q - at), l) {
                                any[(q / sb - s) as usize] = true;
                            }
                            q += l;
                        }
                        let o = (at - s * sb) as usize;
                        self.read(dev, &mut data[o..o + len as usize])?;
                    }
                    at += len;
                }
                for (i, bytes) in data.chunks(sb as usize).enumerate() {
                    let t = s + i as u64;
                    if !any[i] {
                        // A stripe none of whose sources is written
                        // is not written either.
                        self.clear_written(c.id, t);
                        continue;
                    }
                    let mut st = Stripe::zeroed(sh.width);
                    for (unit, src) in st.units.iter_mut().zip(bytes.chunks(SU)) {
                        unit.copy_from_slice(src);
                    }
                    st.compute_parity(sh);
                    self.store_soon(c, sh, t, &st, &all, &all)?;
                    self.set_written(c.id, t);
                }
            }
            // What was held back is written now, and counts as changed.
            self.close_open()?;
            let dirty = std::mem::take(self.dirty.as_mut().expect("a copy is under way"));
            let mut again = std::collections::BTreeSet::new();
            for (id, stripe) in dirty {
                let from_sb = Shape::of(&self.pool.chunks[id as usize])
                    .expect("a data chunk")
                    .stripe_bytes();
                let (mut at, end) = (stripe * from_sb, (stripe + 1) * from_sb);
                while at < end {
                    let len = (end - at).min(p - at % p);
                    if let Some(j) = place.get(&(id, (at / p) as u16)) {
                        let to = j * p + at % p;
                        again.extend(to / sb..(to + len).div_ceil(sb));
                    }
                    at += len;
                }
            }
            stripes = again.into_iter().collect();
            if stripes.is_empty() {
                break;
            }
            // From here on nothing is let in, so this ends.
            last = true;
        }
        // Records in the log name the old chunks' slabs: none may be
        // left to replay once the table names the new chunk.
        self.checkpoint()?;
        let bitmap = self.bitmap_block(c.id);
        for m in &c.members {
            self.dw(m.drive, bitmap_offset(*m), &bitmap);
        }
        self.flush_drives();
        self.evict()
    }

    /// Cuts the device down to `bytes`, rounded up to whole pieces of
    /// a slab's payload, and frees the chunks that leaves empty. What
    /// was stored past the new end is gone: the filesystem must have
    /// been made smaller first. Returns the pieces cut off.
    pub fn shrink(&mut self, bytes: u64) -> Result<u64, Error> {
        let pieces = bytes.div_ceil(crate::layout::slab_payload()) as usize;
        if pieces == 0 {
            return Err(Error::OutOfRange);
        }
        let cut = self.pool.table.len().saturating_sub(pieces);
        if cut == 0 {
            return Ok(0);
        }
        self.close_open()?;
        self.checkpoint()?;
        for id in self.pool.shrink_to(pieces) {
            self.written[id as usize].fill(0);
        }
        self.map = AddrMap::new(&self.pool);
        self.write_map()?;
        Ok(cut as u64)
    }

    /// The largest size of the device at which `drive` could be taken
    /// out; `None` if it cannot be at any size.
    pub fn size_without(&self, drive: DriveId) -> Option<u64> {
        if self.pool.drives.get(drive as usize).is_none_or(|d| d.state == DriveState::Removed) {
            return None;
        }
        Some(self.pool.pieces_without(drive)? as u64 * crate::layout::slab_payload())
    }

    /// Takes a drive out of the pool: everything it holds goes to the
    /// others, slab by slab where a drive has room that holds none of
    /// the chunk, else by repacking the chunk's pieces into narrower
    /// chunks on the drives that stay. A drive that is missing can be
    /// taken out too; what it held is worked out from the others.
    /// Then free space is made chunks of. Returns the steps taken;
    /// `each` is told after every one how many are done.
    ///
    /// `NoRoom`, with nothing changed, if the others cannot hold it
    /// all. Every step is all-or-nothing across a power cut, and a
    /// removal that was cut short carries on when asked again.
    pub fn remove(&mut self, drive: DriveId, mut each: impl FnMut(u64)) -> Result<u64, Error> {
        let i = drive as usize;
        if self.pool.drives.get(i).is_none_or(|d| d.state == DriveState::Removed) {
            return Err(Error::CannotRemove);
        }
        self.close_open()?;
        self.checkpoint()?;
        match self.pool.pieces_without(drive) {
            None => return Err(Error::CannotRemove),
            Some(pieces) if pieces < self.pool.table.len() => return Err(Error::NoRoom),
            Some(_) => {}
        }
        self.pool.drives[i].leaving = true;
        let mut steps = 0;
        let emptied = loop {
            let done = match self.pool.leave_step(drive) {
                Step::Done => break Ok(()),
                Step::NoRoom => break Err(Error::NoRoom),
                Step::Move(chunk, member, to) => self.move_slab(chunk, member, to).map(|_| ()),
                Step::Log(chunk, member, to) => self.move_log(chunk, member, to),
                Step::Repack(new, from) => {
                    let done = self.repack(new, &from);
                    if done.is_err() {
                        let _ = self.pool.free_chunk(new);
                    }
                    done
                }
            };
            if let Err(e) = done {
                break Err(e);
            }
            steps += 1;
            each(steps);
        };
        self.pool.drives[i].leaving = false;
        emptied?;
        self.checkpoint()?;
        self.pool.drives[i].state = DriveState::Removed;
        let dev = self.devs[i].take();
        self.write_map()?;
        if let Some(dev) = dev {
            // It is no drive of the pool's any more, and should not
            // look like one. The map has the last word either way.
            let zero = vec![0u8; B];
            let _ = dev.write(0, &zero);
            let _ = dev.write(tail_super(dev.size()), &zero);
            let _ = dev.flush();
        }
        self.grow()?;
        Ok(steps)
    }

    /// Moves a member of a log chunk to drive `to`. The log is empty
    /// at a checkpoint, and a restart checks whatever it reads of it
    /// and tries every copy, so a new slab's old contents do no harm.
    /// It is given the log's start all the same, to be a third good
    /// copy of it at once and not only from the next checkpoint on.
    fn move_log(&mut self, chunk: ChunkId, member: usize, to: DriveId) -> Result<(), Error> {
        self.checkpoint()?;
        let c = self.pool.chunks[chunk as usize].clone();
        let new = self.pool.move_target(chunk, member, to).map_err(|_| Error::CannotMove)?;
        let mut start = vec![0u8; APPLY_RUN];
        let read = c.members.iter().any(|m| {
            self.readable(m.drive).is_some_and(|dev| dev.read(slab_offset(*m), &mut start).is_ok())
        });
        if !read {
            return Err(Error::Io);
        }
        self.dw(to, slab_offset(new), &start);
        self.flush_drives();
        self.evict()?;
        if self.writable(to).is_none() {
            return Err(Error::Io);
        }
        self.pool.move_member(chunk, member, to).map_err(|_| Error::CannotMove)?;
        self.write_map()
    }

    /// Puts the pieces no address uses at the end of the device, as
    /// zeros. Returns how many; the map is not written here.
    fn reclaim(&mut self) -> Result<u64, Error> {
        let spare = self.pool.spare_pieces();
        let p = crate::layout::slab_payload();
        for &(id, piece) in &spare {
            let start = self.pool.table.len() as u64 * p;
            self.pool.table.push((id, piece));
            self.map = AddrMap::new(&self.pool);
            // The piece may hold what its last addresses left. Whole
            // stripes are forgotten; a stripe it shares with the piece
            // before or after has its share zeroed.
            let sb = self.chunk(id).1.stripe_bytes();
            let coff = piece as u64 * p;
            let head = (sb - coff % sb) % sb;
            let tail = (coff + p) % sb;
            if head > 0 && self.is_written(id, coff / sb) {
                self.write(start, &vec![0u8; head as usize])?;
            }
            if tail > 0 && self.is_written(id, (coff + p) / sb) {
                self.write(start + p - tail, &vec![0u8; tail as usize])?;
            }
            self.discard(start + head, p - head - tail)?;
        }
        if !spare.is_empty() {
            self.flush()?;
            self.checkpoint()?;
        }
        Ok(spare.len() as u64)
    }

    /// Makes data chunks of the free slabs, as many as fit, at the end
    /// of the device. Returns how many.
    fn grow(&mut self) -> Result<u64, Error> {
        self.checkpoint()?;
        let reclaimed = self.reclaim()?;
        let mut pool = self.pool.clone();
        let mut new = Vec::new();
        while let Some(id) = pool.alloc_chunk() {
            new.push(id);
        }
        if new.is_empty() && reclaimed == 0 {
            return Ok(0);
        }
        // A slab that was used before may hold a bitmap of this pool:
        // a new chunk has nothing written, and its slabs must say so
        // before a map names them.
        let zero = vec![0u8; B];
        for m in new.iter().flat_map(|&id| &pool.chunks[id as usize].members) {
            self.dw(m.drive, bitmap_offset(*m), &zero);
        }
        self.flush_drives();
        if !self.sick.borrow().is_empty() {
            // Not on a drive that has just refused a write.
            self.evict()?;
            return Err(Error::Io);
        }
        self.pool = pool;
        self.written.resize(self.pool.chunks.len(), vec![0u64; BITMAP_WORDS]);
        for &id in &new {
            self.written[id as usize].fill(0);
        }
        self.map = AddrMap::new(&self.pool);
        self.write_map()?;
        Ok(new.len() as u64)
    }

    fn written_stripes(&self, chunk: ChunkId) -> Vec<u64> {
        (0..units_per_slab()).filter(|&s| self.is_written(chunk, s)).collect()
    }

    fn data_chunks(&self) -> Vec<ChunkId> {
        self.pool.chunks.iter().filter(|c| Shape::of(c).is_some()).map(|c| c.id).collect()
    }

    /// Verifies every written stripe, repairing what it can.
    pub fn scrub(&mut self) -> ScrubReport {
        // Scrub checks the checksums that are on the drives.
        self.forget_csums();
        let _ = self.close_open();
        let _ = self.sync_log();
        let before = self.stats;
        let mut report = ScrubReport::default();
        'chunks: for id in self.data_chunks() {
            let (c, sh) = self.chunk(id);
            let stripes = self.written_stripes(id);
            for (i, &s) in stripes.iter().enumerate() {
                if i % self.batch() == 0 {
                    if self.breathe().is_err() {
                        report.stopped = true;
                        break 'chunks;
                    }
                    self.read_ahead_stripes(&c, &stripes[i..stripes.len().min(i + self.batch())]);
                }
                if !self.is_written(id, s) {
                    // Discarded since the list was made.
                    continue;
                }
                report.stripes += 1;
                let Ok(mut st) = self.load(&c, &sh, s) else {
                    report.lost.push((id, s));
                    continue;
                };
                // Every block passed its checksum; do data and parity
                // also agree? The data is taken as right.
                let stored: Vec<Vec<u8>> = st.units[sh.data()..].to_vec();
                st.compute_parity(&sh);
                let mut fix = vec![false; sh.width];
                for (i, old) in stored.iter().enumerate() {
                    fix[sh.data() + i] = *old != st.units[sh.data() + i];
                }
                if fix.iter().any(|&f| f) {
                    self.stats.parity_rewritten += 1;
                    self.store(&c, &sh, s, &st, &fix, &fix, 0..BPU, None);
                }
                // A drive that would not take a repair is given up
                // before anything more is read from it.
                if !self.sick.borrow().is_empty() {
                    let _ = self.evict();
                }
            }
        }
        let now = self.stats;
        report.repaired = Stats {
            data_repaired: now.data_repaired - before.data_repaired,
            parity_repaired: now.parity_repaired - before.parity_repaired,
            csum_repaired: now.csum_repaired - before.csum_repaired,
            parity_rewritten: now.parity_rewritten - before.parity_rewritten,
        };
        report
    }

    /// Puts a new drive in place of `drive` and rebuilds onto it every
    /// written stripe that had a member there. Returns the stripes
    /// rebuilt. Nothing is read from the new drive until it is whole.
    pub fn replace(&mut self, drive: DriveId, dev: D) -> Result<u64, Error> {
        // Nothing logged before now may be replayed onto the new drive.
        self.close_open()?;
        self.checkpoint()?;
        let d = drive as usize;
        let uuid = drive_uuid(self.pool.id, drive, self.pool.generation + 1);
        let sb = Superblock { pool: self.pool.id, uuid, index: drive }.encode();
        dev.write(0, &sb).map_err(|_| Error::Io)?;
        dev.write(tail_super(dev.size()), &sb).map_err(|_| Error::Io)?;
        self.forget_csums();
        self.devs[d] = Some(dev);
        self.pool.drives[d].uuid = uuid;
        self.pool.drives[d].state = DriveState::Rebuilding;
        self.write_map()?;
        // Its copy of the log starts here.
        self.checkpoint()?;
        self.rebuild(drive)
    }

    /// Carries on with the rebuilds a stop or a power cut interrupted.
    /// Returns the stripes rebuilt.
    pub fn resume_rebuilds(&mut self) -> Result<u64, Error> {
        let mut rebuilt = 0;
        for d in 0..self.pool.drives.len() {
            if self.pool.drives[d].state == DriveState::Rebuilding && self.devs[d].is_some() {
                rebuilt += self.rebuild(d as DriveId)?;
            }
        }
        Ok(rebuilt)
    }

    fn rebuild(&mut self, drive: DriveId) -> Result<u64, Error> {
        self.close_open()?;
        self.sync_log()?;
        self.forget_csums();
        let mut rebuilt = 0;
        for id in self.data_chunks() {
            let (c, sh) = self.chunk(id);
            let Some(member) = c.members.iter().position(|m| m.drive == drive) else { continue };
            let stripes = self.written_stripes(id);
            // Stripes written from now on reach the new drive as they
            // are written; those discarded need nothing.
            for (i, &s) in stripes.iter().enumerate() {
                if i % self.batch() == 0 {
                    self.breathe()?;
                    self.read_ahead_stripes(&c, &stripes[i..stripes.len().min(i + self.batch())]);
                }
                if !self.is_written(id, s) {
                    continue;
                }
                let st = self.load(&c, &sh, s)?;
                let mut units = vec![false; sh.width];
                units[sh.slot(s, member)] = true;
                // The new slab also holds checksum copies for its
                // neighbours, so all of the stripe's are written again.
                self.store_soon(&c, &sh, s, &st, &units, &vec![true; sh.width])?;
                rebuilt += 1;
            }
            self.sync_log()?;
            let bitmap = self.bitmap_block(id);
            self.put(None, drive, bitmap_offset(c.members[member]), &bitmap);
        }
        // All of it durable before the drive is trusted.
        self.checkpoint()?;
        if self.devs[drive as usize].is_none() {
            // It refused a write and has been given up again.
            return Err(Error::Io);
        }
        self.pool.drives[drive as usize].state = DriveState::Ok;
        self.write_map()?;
        Ok(rebuilt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::{Policy, SlabRef};
    use crate::dev::MemDev;
    use crate::layout::{RESERVED_HEAD, RESERVED_TAIL, SLAB};
    use crate::testutil::Rng;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::Mutex;

    type Devs = Vec<Arc<MemDev>>;

    /// Device contents as they should be, by block number.
    #[derive(Default, Clone)]
    struct Model(BTreeMap<u64, Vec<u8>>);

    impl Model {
        fn write(&mut self, off: u64, data: &[u8]) {
            for (i, blk) in data.chunks(B).enumerate() {
                self.0.insert(off / BLOCK + i as u64, blk.to_vec());
            }
        }

        fn check(&self, a: &mut Array<Arc<MemDev>>) {
            let mut buf = vec![0u8; B];
            for (n, want) in &self.0 {
                a.read(n * BLOCK, &mut buf).unwrap_or_else(|e| panic!("block {n}: {e:?}"));
                assert!(buf == *want, "block {n} differs");
            }
        }
    }

    fn drive_bytes(slabs: u64) -> u64 {
        slabs * SLAB + RESERVED_HEAD + RESERVED_TAIL
    }

    fn make(parity: u8, slabs: &[u64]) -> (Array<Arc<MemDev>>, Devs) {
        let sizes: Vec<u64> = slabs.iter().map(|&n| drive_bytes(n)).collect();
        let devs: Devs = sizes.iter().map(|&s| Arc::new(MemDev::new(s))).collect();
        (make_on(parity, 0xA11CE, &devs), devs)
    }

    /// A new pool on drives that may have been used before.
    fn make_on(parity: u8, id: u64, devs: &Devs) -> Array<Arc<MemDev>> {
        let sizes: Vec<u64> = devs.iter().map(|d| d.size()).collect();
        let mut pool = Pool::new(Policy { parity, max_width: 16 }, &sizes).unwrap().with_id(id);
        pool.alloc_log(1).unwrap();
        pool.fill();
        Array::create(pool, devs.clone()).unwrap()
    }

    /// The same array on copies of the drives, to break in another way.
    fn fork(a: &mut Array<Arc<MemDev>>, devs: &Devs) -> (Array<Arc<MemDev>>, Devs) {
        // What is still waiting in memory belongs on the copies too.
        a.flush().unwrap();
        let devs: Devs = devs.iter().map(|d| Arc::new(d.fork())).collect();
        (Array::assemble(devs.clone()).unwrap(), devs)
    }

    /// Random writes near the start of every chunk and across the
    /// boundaries between chunks, stripes and units.
    fn scribble(a: &mut Array<Arc<MemDev>>, model: &mut Model, rng: &mut Rng, writes: usize) {
        let chunks = a.map().extents();
        for _ in 0..writes {
            let start = a.map().start_of(rng.below(chunks as u64) as usize);
            let near = start + rng.below(600) * BLOCK;
            let off = near.saturating_sub(40 * BLOCK);
            let len = ((1 + rng.below(48)) * BLOCK).min(a.size() - off) as usize;
            let mut data = vec![0u8; len];
            rng.fill(&mut data);
            a.write(off, &data).unwrap();
            model.write(off, &data);
        }
    }

    /// The `n`th data chunk (chunk 0 is the log).
    fn dc(a: &Array<Arc<MemDev>>, n: usize) -> ChunkId {
        a.data_chunks()[n]
    }

    /// 6, 6, 6, 4, 4 and 2 slabs, one of the first three's for the log:
    /// chunks of width 6, 5 and 3.
    const MIXED: [u64; 6] = [6, 6, 6, 4, 4, 2];

    fn mixed(seed: u64, writes: usize) -> (Array<Arc<MemDev>>, Devs, Model) {
        let (mut a, devs) = make(2, &MIXED);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(seed), writes);
        // Tests break the drives next: nothing may still be waiting.
        a.flush().unwrap();
        (a, devs, model)
    }

    #[test]
    fn mixed_pool_has_three_widths() {
        let (a, _) = make(2, &MIXED);
        let mut widths: Vec<usize> = a.data_chunks().iter().map(|&id| a.chunk(id).1.width).collect();
        widths.dedup();
        assert_eq!(widths, [6, 5, 3]);
    }

    #[test]
    fn reads_back_what_was_written() {
        let (mut a, _, model) = mixed(11, 300);
        model.check(&mut a);
        // Unwritten space is zeros, and a long read crosses everything.
        let mut buf = vec![1u8; 64 * B];
        let far = a.map().start_of(1) + 1000 * STRIPE_UNIT;
        a.read(far, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(a.stats, Stats::default());
        let report = a.scrub();
        assert!(report.stripes > 0);
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
    }

    #[test]
    fn rejects_bad_requests() {
        let (mut a, _) = make(2, &[2, 2, 2]);
        let mut buf = vec![0u8; B];
        assert_eq!(a.read(1, &mut buf), Err(Error::Unaligned));
        assert_eq!(a.read(0, &mut buf[..100]), Err(Error::Unaligned));
        assert_eq!(a.read(a.size(), &mut buf), Err(Error::OutOfRange));
        assert_eq!(a.write(a.size() - BLOCK, &[0u8; 2 * B]), Err(Error::OutOfRange));
        assert!(a.write(a.size() - BLOCK, &buf).is_ok());
    }

    #[test]
    fn survives_any_two_drives() {
        let (mut a, devs, model) = mixed(12, 120);
        for x in 0..MIXED.len() {
            for y in x..MIXED.len() {
                let (mut b, _) = fork(&mut a, &devs);
                b.fail_drive(x as DriveId);
                b.fail_drive(y as DriveId);
                model.check(&mut b);
            }
        }
    }

    #[test]
    fn three_drives_gone_is_data_loss_not_bad_data() {
        let (mut a, _, model) = mixed(13, 60);
        for d in 0..3 {
            a.fail_drive(d);
        }
        let mut buf = vec![0u8; B];
        let mut lost = 0;
        for (n, want) in &model.0 {
            match a.read(n * BLOCK, &mut buf) {
                Ok(()) => assert!(buf == *want),
                Err(Error::DataLoss { .. }) => lost += 1,
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(lost > 0);
    }

    #[test]
    fn writes_while_degraded_then_loses_other_drives() {
        let (mut a, devs, mut model) = mixed(14, 80);
        a.fail_drive(1);
        a.fail_drive(4);
        scribble(&mut a, &mut model, &mut Rng::new(15), 80);
        model.check(&mut a);
        // New drives in their place, rebuilt one at a time.
        assert!(a.replace(1, Arc::new(MemDev::new(drive_bytes(MIXED[1])))).unwrap() > 0);
        model.check(&mut a);
        assert!(a.replace(4, Arc::new(MemDev::new(drive_bytes(MIXED[4])))).unwrap() > 0);
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        // Whole again: any two of the others may now go.
        drop(devs);
        a.fail_drive(0);
        a.fail_drive(2);
        model.check(&mut a);
    }

    /// Offsets on drives of every unit of the first written stripe of a
    /// chunk, by slot.
    fn units_of(a: &Array<Arc<MemDev>>, chunk: ChunkId) -> (u64, Vec<(DriveId, u64)>) {
        let (c, sh) = a.chunk(chunk);
        let s = a.written_stripes(chunk)[0];
        let at = (0..sh.width)
            .map(|slot| {
                let m = c.members[sh.member(s, slot)];
                (m.drive, unit_offset(m, s))
            })
            .collect();
        (s, at)
    }

    #[test]
    fn repairs_corruption_and_bad_sectors() {
        let (mut a, devs, model) = mixed(16, 100);
        let (_, at) = units_of(&a, dc(&a, 0));
        // Width 6: slots 0..4 data, 4 and 5 parity. Damage two data
        // units in the same block row, and a parity unit elsewhere.
        devs[at[0].0 as usize].corrupt(at[0].1 + 100);
        devs[at[2].0 as usize].set_unreadable(at[2].1);
        devs[at[5].0 as usize].corrupt(at[5].1 + 5 * BLOCK);
        let report = a.scrub();
        assert!(report.lost.is_empty());
        assert_eq!(report.repaired.data_repaired, 2);
        assert_eq!(report.repaired.parity_repaired, 1);
        model.check(&mut a);
        // Put right on the drives, not just in the answer.
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_read_repairs_what_it_trips_over() {
        let (mut a, devs, model) = mixed(17, 100);
        let (_, at) = units_of(&a, dc(&a, 2));
        devs[at[1].0 as usize].corrupt(at[1].1);
        model.check(&mut a);
        assert_eq!(a.stats.data_repaired, 1);
        model.check(&mut a);
        assert_eq!(a.stats.data_repaired, 1);
    }

    #[test]
    fn three_bad_blocks_in_a_row_are_reported_lost() {
        let (mut a, devs, _) = mixed(18, 100);
        let (s, at) = units_of(&a, dc(&a, 0));
        for slot in [0, 1, 4] {
            devs[at[slot].0 as usize].corrupt(at[slot].1 + 3 * BLOCK);
        }
        assert_eq!(a.scrub().lost, [(dc(&a, 0), s)]);
    }

    #[test]
    fn a_lost_write_is_noticed() {
        let (mut a, devs) = make(2, &[2, 2, 2, 2]);
        let mut model = Model::default();
        let old = vec![1u8; 2 * SU];
        a.write(0, &old).unwrap();
        // Drive 0 acknowledges the next writes and keeps none of them:
        // its data and its own checksum copy both stay old.
        devs[0].set_drop_writes(true);
        let new = vec![2u8; 2 * SU];
        a.write(0, &new).unwrap();
        a.flush().unwrap();
        devs[0].set_drop_writes(false);
        model.write(0, &new);
        model.check(&mut a);
        assert!(a.stats.data_repaired + a.stats.parity_repaired > 0);
        let again = a.scrub();
        assert!(again.lost.is_empty());
        model.check(&mut a);
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_bad_checksum_copy_does_not_cost_the_data() {
        let (mut a, devs, model) = mixed(19, 60);
        let (c, sh) = a.chunk(dc(&a, 0));
        let s = a.written_stripes(c.id)[0];
        // Break two of the three copies of one unit's checksums.
        let member = sh.member(s, 0);
        for copy in [0, 2] {
            let holder = c.members[sh.csum_holder(member, copy)];
            let (off, range) = csum_place(holder, copy, s);
            devs[holder.drive as usize].corrupt(off + range.start as u64);
        }
        let report = a.scrub();
        assert!(report.lost.is_empty());
        assert_eq!(report.repaired.data_repaired, 0);
        assert!(report.repaired.csum_repaired > 0);
        // Reads now go by the mended copies, also those kept in memory.
        let before = a.stats;
        let mut blk = vec![0u8; B];
        a.read(a.map().start_of(0) + s * sh.stripe_bytes(), &mut blk).unwrap();
        model.check(&mut a);
        assert_eq!(a.stats, before, "a read after the scrub found more to mend");
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    #[test]
    fn scrub_mends_a_single_bad_checksum_copy() {
        let (mut a, devs, model) = mixed(21, 60);
        let (c, sh) = a.chunk(dc(&a, 0));
        let s = a.written_stripes(c.id)[0];
        for copy in 0..3 {
            let member = sh.member(s, copy);
            let holder = c.members[sh.csum_holder(member, copy)];
            let (off, range) = csum_place(holder, copy, s);
            devs[holder.drive as usize].corrupt(off + range.start as u64 + 8);
        }
        let report = a.scrub();
        assert!(report.lost.is_empty());
        assert_eq!(report.repaired, Stats { csum_repaired: 3, ..Stats::default() });
        assert_eq!(a.scrub().repaired, Stats::default());
        model.check(&mut a);
    }

    #[test]
    fn scrub_finds_parity_that_disagrees_with_data() {
        let (mut a, devs) = make(2, &[2, 2, 2, 2]);
        a.write(0, &vec![5u8; SU]).unwrap();
        a.flush().unwrap();
        // Stale parity with checksums to match: write P as it would be
        // for other data, through the engine's own store.
        let (c, sh) = a.chunk(dc(&a, 0));
        let mut st = a.load(&c, &sh, 0).unwrap();
        st.units[sh.data()].fill(9);
        let mut only_p = vec![false; sh.width];
        only_p[sh.data()] = true;
        a.store(&c, &sh, 0, &st, &only_p, &only_p, 0..BPU, None);
        let report = a.scrub();
        assert_eq!(report.repaired.parity_rewritten, 1);
        assert_eq!(a.scrub().repaired, Stats::default());
        drop(devs);
    }

    #[test]
    fn reopens_after_a_clean_stop() {
        let (mut a, devs, mut model) = mixed(22, 60);
        a.set_log_limit(2 << 20).unwrap();
        scribble(&mut a, &mut model, &mut Rng::new(23), 60);
        assert!(a.log_resets > 0, "the small log filled and started again");
        drop(a);
        let mut b = Array::assemble(devs.clone()).unwrap();
        model.check(&mut b);
        let report = b.scrub();
        assert!(report.stripes > 0);
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
    }

    #[test]
    fn assembles_from_drives_in_any_order() {
        let (a, devs, model) = mixed(24, 60);
        drop(a);
        let mut shuffled = devs.clone();
        shuffled.reverse();
        shuffled.swap(1, 4);
        let mut b = Array::assemble(shuffled).unwrap();
        model.check(&mut b);
        assert_eq!(b.scrub().repaired, Stats::default());
        // Without two of them, and with a blank drive thrown in.
        drop(b);
        let some = vec![
            devs[5].clone(),
            Arc::new(MemDev::new(drive_bytes(6))),
            devs[0].clone(),
            devs[3].clone(),
            devs[2].clone(),
        ];
        let mut b = Array::assemble(some).unwrap();
        model.check(&mut b);
        let states: Vec<DriveState> = b.pool().drives.iter().map(|d| d.state).collect();
        use DriveState::{Missing, Ok as Good};
        assert_eq!(states, [Good, Missing, Good, Good, Missing, Good]);
    }

    #[test]
    fn a_drive_that_comes_back_is_not_trusted() {
        let (mut a, devs, mut model) = mixed(25, 60);
        a.fail_drive(1);
        scribble(&mut a, &mut model, &mut Rng::new(26), 60);
        a.flush().unwrap();
        drop(a);
        // Drive 1 is back at the next start, with what it had before.
        let mut b = Array::assemble(devs.clone()).unwrap();
        assert_eq!(b.pool().drives[1].state, DriveState::Missing);
        model.check(&mut b);
        // It can serve as its own replacement, rebuilt in full.
        assert!(b.replace(1, devs[1].clone()).unwrap() > 0);
        assert_eq!(b.pool().drives[1].state, DriveState::Ok);
        let report = b.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        b.fail_drive(0);
        b.fail_drive(2);
        model.check(&mut b);
        // And once more from the drives alone.
        drop(b);
        let mut c = Array::assemble(devs.clone()).unwrap();
        assert_eq!(c.pool().drives[0].state, DriveState::Missing);
        assert_eq!(c.pool().drives[1].state, DriveState::Ok);
        model.check(&mut c);
    }

    #[test]
    fn too_few_drives_is_refused() {
        let (mut a, devs, _) = mixed(27, 30);
        a.fail_drive(1);
        drop(a);
        // Three of the five the pool still counts on.
        let three = vec![devs[0].clone(), devs[2].clone(), devs[3].clone()];
        assert!(matches!(Array::assemble(three), Err(Error::TooFewDrives)));
        // The drive given up earlier, alone: its old map expects five more.
        assert!(matches!(Array::assemble(vec![devs[1].clone()]), Err(Error::TooFewDrives)));
        // Nothing was changed by the refusals.
        let four = vec![devs[0].clone(), devs[2].clone(), devs[3].clone(), devs[5].clone()];
        assert!(Array::assemble(four).is_ok());
    }

    #[test]
    fn drives_that_are_not_one_pool() {
        let (a, devs) = make(2, &[2, 2, 2]);
        let (b, others) = make(2, &[2, 2, 2]);
        drop((a, b));
        let other = make_on(2, 0xB0B, &others);
        drop(other);
        let mixed = vec![devs[0].clone(), others[1].clone(), devs[2].clone()];
        assert!(matches!(Array::assemble(mixed), Err(Error::MixedPools)));
        let blank: Devs = vec![Arc::new(MemDev::new(drive_bytes(2)))];
        assert!(matches!(Array::assemble(blank), Err(Error::NotAPool)));
        assert!(matches!(Array::<Arc<MemDev>>::assemble(vec![]), Err(Error::NotAPool)));
    }

    /// Six drives of three slabs with chunks only four wide, and only
    /// `chunks` of them: room to move slabs about.
    fn roomy(chunks: usize) -> (Array<Arc<MemDev>>, Devs) {
        let devs: Devs = (0..6).map(|_| Arc::new(MemDev::new(drive_bytes(3)))).collect();
        let sizes = vec![drive_bytes(3); 6];
        let mut pool =
            Pool::new(Policy { parity: 2, max_width: 4 }, &sizes).unwrap().with_id(0xF00D);
        pool.alloc_log(1).unwrap();
        for _ in 0..chunks {
            pool.alloc_chunk().unwrap();
        }
        (Array::create(pool, devs.clone()).unwrap(), devs)
    }

    /// A drive with a free slab that holds no slab of `chunk`.
    fn elsewhere(a: &Array<Arc<MemDev>>, chunk: ChunkId) -> DriveId {
        let c = &a.pool().chunks[chunk as usize];
        a.pool()
            .drives
            .iter()
            .find(|d| d.free_slabs() > 0 && c.members.iter().all(|m| m.drive != d.id))
            .expect("room elsewhere")
            .id
    }

    #[test]
    fn discard_forgets_whole_stripes_only() {
        let (mut a, devs) = make(2, &[2, 2, 2, 2]);
        let sb = Shape::of(&a.pool().chunks[dc(&a, 0) as usize]).unwrap().stripe_bytes();
        let mut data = vec![0u8; 4 * sb as usize];
        Rng::new(40).fill(&mut data);
        a.write(0, &data).unwrap();
        assert_eq!(a.discard(1, sb), Err(Error::Unaligned));
        assert_eq!(a.discard(0, a.size() + BLOCK), Err(Error::OutOfRange));
        // From the second block to a block into the fourth stripe:
        // stripes 1 and 2 lie wholly inside.
        assert_eq!(a.discard(BLOCK, 3 * sb), Ok(2));
        let mut want = data.clone();
        want[sb as usize..3 * sb as usize].fill(0);
        for round in 0..2 {
            let mut got = vec![1u8; want.len()];
            a.read(0, &mut got).unwrap();
            assert!(got == want, "round {round}");
            let report = a.scrub();
            assert_eq!((report.stripes, report.repaired, report.lost.len()), (2, Stats::default(), 0));
            // The same after a stop and a start.
            a.flush().unwrap();
            a = Array::assemble(devs.clone()).unwrap();
        }
        // A forgotten stripe takes writes again, zeros around them.
        a.write(sb + BLOCK, &data[..B]).unwrap();
        want[sb as usize + B..sb as usize + 2 * B].copy_from_slice(&data[..B]);
        let mut got = vec![1u8; want.len()];
        a.read(0, &mut got).unwrap();
        assert!(got == want);
        assert_eq!(a.discard(0, 0), Ok(0));
    }

    #[test]
    fn discard_of_everything_then_new_writes() {
        let (mut a, devs, model) = mixed(41, 80);
        assert!(a.discard(0, a.size()).unwrap() > 0);
        let mut buf = vec![1u8; B];
        for n in model.0.keys() {
            a.read(n * BLOCK, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0), "block {n} after discard");
        }
        assert_eq!(a.scrub().stripes, 0);
        // Not flushed: the discard is in the log and replays.
        drop(a);
        let mut a = Array::assemble(devs.clone()).unwrap();
        assert_eq!(a.scrub().stripes, 0);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(42), 80);
        model.check(&mut a);
        let (mut b, _) = fork(&mut a, &devs);
        b.fail_drive(0);
        b.fail_drive(3);
        model.check(&mut b);
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
    }

    #[test]
    fn a_slab_moves_and_the_chunk_is_as_good_as_before() {
        let (mut a, devs) = roomy(2);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(43), 80);
        let chunk = dc(&a, 0);
        let old = a.pool().chunks[chunk as usize].members[1];
        let to = elsewhere(&a, chunk);
        let free = a.pool().drives[old.drive as usize].free_slabs();
        assert!(a.move_slab(chunk, 1, to).unwrap() > 0);
        let new = a.pool().chunks[chunk as usize].members[1];
        assert_eq!(new.drive, to);
        // The new slab can speak for the chunk on its own.
        let mut blk = vec![0u8; B];
        devs[to as usize].read(bitmap_offset(new), &mut blk).unwrap();
        assert!(blk == a.bitmap_block(chunk), "the new slab's bitmap");
        devs[old.drive as usize].read(bitmap_offset(old), &mut blk).unwrap();
        assert!(blk.iter().all(|&b| b == 0), "the old slab's bitmap is gone");
        assert_eq!(a.pool().drives[old.drive as usize].free_slabs(), free + 1);
        model.check(&mut a);
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        assert_eq!(a.stats, Stats::default());
        // More writes, then any two drives may go.
        scribble(&mut a, &mut model, &mut Rng::new(44), 40);
        a.flush().unwrap();
        for x in 0..6 {
            for y in x..6 {
                let (mut b, _) = fork(&mut a, &devs);
                assert_eq!(b.pool().chunks[chunk as usize].members[1], new, "the map is on disk");
                b.fail_drive(x);
                b.fail_drive(y);
                model.check(&mut b);
            }
        }
        // And back again, onto the slab it left.
        a.move_slab(chunk, 1, old.drive).unwrap();
        assert_eq!(a.pool().chunks[chunk as usize].members[1], old);
        model.check(&mut a);
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_slab_moves_off_a_drive_that_is_gone() {
        let (mut a, _devs) = roomy(1);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(45), 60);
        let chunk = dc(&a, 0);
        let members = a.pool().chunks[chunk as usize].members.clone();
        let to = elsewhere(&a, chunk);
        a.fail_drive(members[2].drive);
        a.move_slab(chunk, 2, to).unwrap();
        // Whole again: two more of its drives may go.
        a.fail_drive(members[0].drive);
        a.fail_drive(members[3].drive);
        model.check(&mut a);
    }

    #[test]
    fn a_slab_does_not_move_where_it_cannot() {
        let (mut a, _devs) = roomy(2);
        let chunk = dc(&a, 0);
        let members = a.pool().chunks[chunk as usize].members.clone();
        assert_eq!(a.move_slab(chunk, 0, members[1].drive), Err(Error::CannotMove));
        assert_eq!(a.move_slab(0, 0, 5), Err(Error::CannotMove), "the log's slabs do not move yet");
        assert_eq!(a.move_slab(chunk, 9, 5), Err(Error::CannotMove));
        let to = elsewhere(&a, chunk);
        a.fail_drive(to);
        assert_eq!(a.move_slab(chunk, 0, to), Err(Error::CannotMove));
        assert_eq!(a.pool().chunks[chunk as usize].members, members);
    }

    #[test]
    fn a_drive_is_added_and_the_pool_grows() {
        let (mut a, mut devs, mut model) = mixed(46, 80);
        let (size, chunks) = (a.size(), a.pool().chunks.len());
        assert_eq!(a.rebalance(|_| ()), Ok((0, 0, 0)), "a full pool has nothing to level");
        let small = Arc::new(MemDev::new(drive_bytes(1) - BLOCK));
        assert_eq!(a.add(small), Err(Error::CannotAdd));
        assert_eq!(a.pool().drives.len(), 6);

        let new = Arc::new(MemDev::new(drive_bytes(6)));
        assert_eq!(a.member(&new), None);
        assert_eq!(a.add(new.clone()), Ok(6));
        devs.push(new.clone());
        assert_eq!(a.member(&new), Some(6));
        assert_eq!(a.size(), size, "no larger until there is room for chunks");
        let mut told = 0;
        let (moves, _, made) = a.rebalance(|n| told = n).unwrap();
        assert!(moves > 0 && made > 0 && told == moves, "{moves} moves, {made} chunks");
        assert_eq!(a.pool().chunks.len(), chunks + made as usize);
        assert!(a.size() > size);
        let free: Vec<u32> = a.pool().drives.iter().map(|d| d.free_slabs()).collect();
        let pieces = (a.size() - size) / crate::layout::slab_payload();
        eprintln!("free {free:?}, grown by {pieces} pieces");
        assert!(free.iter().sum::<u32>() <= 1, "nearly all of the room is used: {free:?}");
        assert_eq!(a.rebalance(|_| ()), Ok((0, 0, 0)));

        // What was there is there, and the new end reads as zeros
        // though its slabs held other chunks' data before.
        model.check(&mut a);
        let mut buf = vec![1u8; 64 * B];
        for off in [size, a.size() - buf.len() as u64] {
            a.read(off, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0), "new space at {off}");
        }
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        assert_eq!(a.stats, Stats::default());

        // Writes all over, the new chunks included; then any two of
        // the seven drives may go.
        scribble(&mut a, &mut model, &mut Rng::new(47), 120);
        assert!(model.0.keys().any(|n| n * BLOCK >= size), "the new space was written");
        a.flush().unwrap();
        for x in 0..7 {
            for y in x..7 {
                let (mut b, _) = fork(&mut a, &devs);
                assert_eq!(b.size(), a.size());
                b.fail_drive(x);
                b.fail_drive(y);
                model.check(&mut b);
            }
        }
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_new_chunk_does_not_believe_an_old_bitmap() {
        // A power cut at the end of a slab move can leave the freed
        // slab with the bitmap of the chunk it was in.
        let (mut a, devs) = roomy(1);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(48), 60);
        a.flush().unwrap();
        let chunk = dc(&a, 0);
        let stale = a.bitmap_block(chunk);
        let used: Vec<SlabRef> =
            a.pool().chunks.iter().flat_map(|c| c.members.clone()).collect();
        for (drive, dev) in devs.iter().enumerate() {
            for slab in 0..3 {
                let m = SlabRef { drive: drive as DriveId, slab };
                if !used.contains(&m) {
                    dev.write(bitmap_offset(m), &stale).unwrap();
                }
            }
        }
        let (size, stripes) = (a.size(), a.scrub().stripes);
        let (_, _, made) = a.rebalance(|_| ()).unwrap();
        assert!(made > 0 && a.size() > size);
        for round in 0..2 {
            let mut buf = vec![1u8; 64 * B];
            a.read(size, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0), "round {round}");
            let report = a.scrub();
            assert_eq!((report.stripes, report.lost.len()), (stripes, 0), "round {round}");
            a = Array::assemble(devs.clone()).unwrap();
        }
        model.check(&mut a);
    }

    #[test]
    fn a_drive_that_refuses_writes_is_given_up() {
        let (mut a, devs, mut model) = mixed(50, 80);
        devs[2].set_fail_writes(true);
        scribble(&mut a, &mut model, &mut Rng::new(51), 80);
        a.flush().unwrap();
        assert_eq!(a.evicted, 1);
        assert_eq!(a.pool().drives[2].state, DriveState::Missing);
        model.check(&mut a);
        // Its stale contents are not used if it turns up again, and
        // one more drive may go.
        devs[2].set_fail_writes(false);
        for x in [0, 1, 3, 4, 5] {
            let (mut b, _) = fork(&mut a, &devs);
            assert_eq!(b.pool().drives[2].state, DriveState::Missing);
            b.fail_drive(x);
            model.check(&mut b);
        }
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
    }

    #[test]
    fn a_third_failing_drive_is_an_error_not_a_loss() {
        let (mut a, devs, mut model) = mixed(52, 60);
        for d in [1, 4] {
            devs[d].set_fail_writes(true);
            scribble(&mut a, &mut model, &mut Rng::new(53 + d as u64), 20);
            a.flush().unwrap();
        }
        assert_eq!(a.evicted, 2);
        model.check(&mut a);
        // A third cannot be given up: writes fail, and what was
        // written before is still read.
        devs[0].set_fail_writes(true);
        let failed = (0..40).any(|i| {
            a.write(i * 64 * BLOCK, &vec![9u8; 64 * B]).and_then(|_| a.flush()).is_err()
        });
        assert!(failed, "writes went on with three drives refusing them");
        assert_eq!(a.evicted, 2);
        assert_ne!(a.pool().drives[0].state, DriveState::Missing);
    }

    #[test]
    fn a_sector_that_cannot_be_rewritten_costs_the_drive_not_the_data() {
        let (mut a, devs, model) = mixed(56, 60);
        let (c, sh) = a.chunk(dc(&a, 0));
        let s = a.written_stripes(c.id)[0];
        let m = c.members[sh.member(s, 0)];
        let off = unit_offset(m, s);
        devs[m.drive as usize].corrupt(off);
        devs[m.drive as usize].set_unwritable(off);
        let report = a.scrub();
        assert!(report.lost.is_empty());
        assert_eq!(a.evicted, 1);
        assert_eq!(a.pool().drives[m.drive as usize].state, DriveState::Missing);
        model.check(&mut a);
        // Nothing is left to mend over and over.
        let again = a.scrub();
        assert_eq!((again.repaired, again.lost.len()), (Stats::default(), 0));
    }

    #[test]
    fn a_move_or_a_rebuild_onto_a_drive_that_refuses_writes_fails() {
        let (mut a, devs) = roomy(1);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(57), 60);
        let chunk = dc(&a, 0);
        let members = a.pool().chunks[chunk as usize].members.clone();
        let to = elsewhere(&a, chunk);
        // The slab it would get has a sector that cannot be written.
        let target = a.pool().move_target(chunk, 0, to).unwrap();
        devs[to as usize].set_unwritable(unit_offset(target, a.written_stripes(chunk)[0]));
        assert_eq!(a.move_slab(chunk, 0, to), Err(Error::Io));
        assert_eq!(a.pool().chunks[chunk as usize].members, members, "the map is as it was");
        assert_eq!(a.pool().drives[to as usize].state, DriveState::Missing);
        model.check(&mut a);

        // A replacement that takes its superblock and nothing more.
        let gone = members[1].drive;
        a.fail_drive(gone);
        let new = Arc::new(MemDev::new(drive_bytes(3)));
        new.set_unwritable(unit_offset(members[1], a.written_stripes(chunk)[0]));
        assert_eq!(a.replace(gone, new), Err(Error::Io));
        assert_eq!(a.pool().drives[gone as usize].state, DriveState::Missing);
        model.check(&mut a);
    }

    #[test]
    fn a_stream_of_odd_sized_writes_is_written_as_whole_stripes() {
        let (mut a, devs) = make(2, &[3, 3, 3, 3, 3]);
        let sb = Shape::of(&a.pool().chunks[dc(&a, 0) as usize]).unwrap().stripe_bytes();
        let mut model = Model::default();
        let mut rng = Rng::new(60);
        // Seven blocks at a time from block 3 on: no request is a
        // stripe, or starts or ends on one.
        let mut off = 3 * BLOCK;
        while off < 6 * sb {
            let mut data = vec![0u8; 7 * B];
            rng.fill(&mut data);
            a.write(off, &data).unwrap();
            model.write(off, &data);
            off += 7 * BLOCK;
        }
        // Reads see what is held back, and nothing went the long way:
        // only the stripes at the two ends are still in part.
        model.check(&mut a);
        assert!(a.in_log.is_empty(), "a stripe was read back and logged");
        assert_eq!(a.open.len(), 2);
        a.flush().unwrap();
        assert!(a.open.is_empty());
        let mut b = Array::assemble(devs.clone()).unwrap();
        model.check(&mut b);
        let report = b.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));

        // Parts of many stripes, none ever finished: they go to the log
        // once there are too many to hold.
        for i in 0..2 * OPEN_STRIPES as u64 {
            let mut data = vec![0u8; B];
            rng.fill(&mut data);
            a.write(8 * sb + i * sb + BLOCK, &data).unwrap();
            model.write(8 * sb + i * sb + BLOCK, &data);
            assert!(a.open.len() <= OPEN_STRIPES + 1);
        }
        assert!(!a.in_log.is_empty());
        // A discard forgets what is held back for the stripes it covers.
        let held = *a.open.keys().next().unwrap();
        let start = a.map().start_of(0) + held.1 * sb;
        a.discard(start, sb).unwrap();
        assert!(!a.open.contains_key(&held));
        model.write(start, &vec![0u8; sb as usize]);
        model.check(&mut a);
        a.flush().unwrap();
        let mut c = Array::assemble(devs.clone()).unwrap();
        model.check(&mut c);
        assert_eq!(c.scrub().repaired, Stats::default());
    }

    #[test]
    fn narrow_chunks_are_repacked_into_wide_ones_when_a_drive_is_added() {
        // Five drives of seven slabs: a log slab on three, and chunks
        // of width five.
        let (mut a, mut devs) = make(2, &[7, 7, 7, 7, 7]);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(70), 150);
        a.flush().unwrap();
        let size = a.size();
        let piece = crate::layout::slab_payload();
        assert!(a.pool().is_plain());

        let new = Arc::new(MemDev::new(drive_bytes(7)));
        assert_eq!(a.add(new.clone()), Ok(5));
        devs.push(new);
        let (moves, widened, _) = a.rebalance(|_| ()).unwrap();
        assert!(moves > 0 && widened > 0, "{moves} moves, {widened} widened");
        // Seven more slabs of a width of six hold four sixths of their
        // number in data at best; chunks left at five would have held
        // less than what was gained.
        let gained = (a.size() - size) / piece;
        assert!(gained >= 4, "gained {gained} pieces");
        let widths: Vec<usize> =
            a.pool().table.iter().map(|e| a.pool().chunks[e.0 as usize].width()).collect();
        let wide = widths.iter().filter(|&&w| w == 6).count();
        assert!(wide * 2 > widths.len(), "most of the device is on wide chunks: {widths:?}");
        assert!(a.pool().spare_pieces().is_empty(), "every piece is in use");
        assert!(!a.pool().is_plain());

        // Every address has its data; the new end is zeros.
        model.check(&mut a);
        let mut buf = vec![1u8; 64 * B];
        for off in [size, a.size() - buf.len() as u64] {
            a.read(off, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0), "new space at {off}");
        }
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        assert_eq!(a.rebalance(|_| ()), Ok((0, 0, 0)));

        // From the drives alone, written all over, and with any two of
        // the six drives gone.
        drop(a);
        let mut a = Array::assemble(devs.clone()).unwrap();
        assert!(a.size() > size);
        model.check(&mut a);
        scribble(&mut a, &mut model, &mut Rng::new(71), 150);
        a.flush().unwrap();
        for x in 0..6 {
            for y in x..6 {
                let (mut b, _) = fork(&mut a, &devs);
                b.fail_drive(x);
                b.fail_drive(y);
                model.check(&mut b);
            }
        }
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    /// Checks that `drive` is out of the pool and holds none of it.
    fn is_out(a: &Array<Arc<MemDev>>, drive: DriveId) {
        assert_eq!(a.pool().drives[drive as usize].state, DriveState::Removed);
        for c in &a.pool().chunks {
            assert!(c.members.iter().all(|m| m.drive != drive), "chunk {} is still on drive {drive}", c.id);
        }
    }

    #[test]
    fn a_drive_is_taken_out_of_the_pool() {
        // Six drives of seven slabs, with the log on the first three:
        // every chunk is on every drive, so none can go slab by slab.
        let (mut a, devs) = make(2, &[7, 7, 7, 7, 7, 7]);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(80), 200);
        a.flush().unwrap();
        let size = a.size();
        assert_eq!(a.remove(9, |_| ()), Err(Error::CannotRemove));
        assert_eq!(a.remove(0, |_| ()), Err(Error::NoRoom), "a full pool cannot do with less");
        assert!(a.pool().drives.iter().all(|d| d.state == DriveState::Ok && !d.leaving));
        model.check(&mut a);

        // Made as much smaller as it has to be, and no more.
        let fits = a.size_without(0).unwrap();
        assert!(fits < size && fits > size / 2, "{fits} of {size}");
        let piece = crate::layout::slab_payload();
        assert_eq!(a.shrink(fits + piece), Ok((size - fits) / piece - 1));
        assert_eq!(a.remove(0, |_| ()), Err(Error::NoRoom), "one piece too many");
        assert_eq!(a.shrink(fits), Ok(1));
        assert_eq!(a.shrink(fits), Ok(0));
        assert_eq!(a.size(), fits);
        model.0.retain(|n, _| n * BLOCK < fits);
        model.check(&mut a);

        let mut told = 0;
        let steps = a.remove(0, |n| told = n).unwrap();
        assert!(steps > 0 && told == steps);
        is_out(&a, 0);
        assert!(a.size() >= fits);
        assert_eq!(a.remove(0, |_| ()), Err(Error::CannotRemove));
        model.check(&mut a);
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));

        // It is not missed: the five that are left are the whole pool,
        // and any two of them may go.
        drop(a);
        let mut b = Array::assemble(devs[1..].to_vec()).unwrap();
        is_out(&b, 0);
        assert!(b.pool().drives[1..].iter().all(|d| d.state == DriveState::Ok));
        model.check(&mut b);
        scribble(&mut b, &mut model, &mut Rng::new(81), 150);
        b.flush().unwrap();
        for x in 1..6 {
            for y in x..6 {
                let (mut c, _) = fork(&mut b, &devs);
                c.fail_drive(x);
                c.fail_drive(y);
                model.check(&mut c);
            }
        }
        // The drive that left does not pass for one of the pool's, and
        // a new one can be added in its stead.
        assert_eq!(b.member(&devs[0]), None);
        assert_eq!(b.add(Arc::new(MemDev::new(drive_bytes(7)))), Ok(6));
        let (_, _, _) = b.rebalance(|_| ()).unwrap();
        assert!(b.size() > fits);
        model.check(&mut b);
        assert_eq!(b.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_missing_drive_is_taken_out_instead_of_replaced() {
        let (mut a, devs, mut model) = mixed(82, 120);
        a.fail_drive(1);
        scribble(&mut a, &mut model, &mut Rng::new(83), 60);
        a.flush().unwrap();
        let fits = a.size_without(1).unwrap();
        assert!(fits < a.size());
        a.shrink(fits).unwrap();
        model.0.retain(|n, _| n * BLOCK < fits);
        a.remove(1, |_| ()).unwrap();
        is_out(&a, 1);
        model.check(&mut a);
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        // Whole again without it: two more may go.
        for (x, y) in [(0, 2), (3, 4), (2, 5), (0, 0)] {
            let (mut b, _) = fork(&mut a, &devs);
            assert_eq!(b.pool().drives[x as usize].state, DriveState::Ok);
            b.fail_drive(x);
            b.fail_drive(y);
            model.check(&mut b);
        }
    }

    /// Requests for a long job to let in: each time, a few writes, now
    /// and then a discard of a stretch that was written, a flush, and
    /// a look at something written before.
    fn chatter(
        a: &mut Array<Arc<MemDev>>,
        model: &Arc<Mutex<Model>>,
        seed: u64,
    ) -> Arc<Mutex<u64>> {
        let model = model.clone();
        let calls = Arc::new(Mutex::new(0u64));
        let count = calls.clone();
        let mut rng = Rng::new(seed);
        let mut pauses = 0u64;
        a.set_breather(Some(Box::new(move |a| {
            // Jobs pause often when someone is there to be let in; one
            // pause in eight is enough to make use of.
            pauses += 1;
            if !pauses.is_multiple_of(8) {
                return;
            }
            let mut model = model.lock().unwrap();
            *count.lock().unwrap() += 1;
            scribble(a, &mut model, &mut rng, 2);
            // One of a dozen megabytes spread over the device: written
            // in full, whole stripes and all, or forgotten.
            for _ in 0..4 {
                let off = rng.below(12) * (a.size() / 12) / (1 << 20) * (1 << 20);
                match rng.below(6) {
                    0 => a.flush().unwrap(),
                    1 | 2 => {
                        let mut data = vec![0u8; 1 << 20];
                        rng.fill(&mut data);
                        a.write(off, &data).unwrap();
                        model.write(off, &data);
                    }
                    3 => {
                        // Whole stripes of it are forgotten and read as
                        // zeros from now on; the rest stays as it was.
                        a.discard(off, 1 << 20).unwrap();
                        let mut now = vec![0u8; 1 << 20];
                        a.read(off, &mut now).unwrap();
                        for (i, blk) in now.chunks(B).enumerate() {
                            let n = off / BLOCK + i as u64;
                            let was = model.0.get(&n);
                            assert!(
                                blk.iter().all(|&b| b == 0) || was.is_some_and(|w| w == blk),
                                "block {n} after a discard"
                            );
                        }
                        model.write(off, &now);
                    }
                    _ => {}
                }
            }
            if let Some((&n, want)) = model.0.range(rng.below(a.size() / BLOCK)..).next() {
                let mut buf = vec![0u8; B];
                a.read(n * BLOCK, &mut buf).unwrap();
                assert!(buf == *want, "block {n} differs while a job runs");
            }
        })));
        calls
    }

    fn settled(a: &mut Array<Arc<MemDev>>, model: &Arc<Mutex<Model>>) {
        a.set_breather(None);
        a.flush().unwrap();
        model.lock().unwrap().check(a);
        let report = a.scrub();
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        // Nor did any read on the way have to put something right:
        // parity would hide a stripe that a copy had missed.
        assert_eq!(a.stats, Stats::default());
    }

    #[test]
    fn requests_are_served_while_long_jobs_run() {
        jobs_with_requests(false);
    }

    /// The same where a flush stops at the log, so that blocks are
    /// still waiting to be written in place whenever a job goes on.
    #[test]
    fn requests_are_served_while_long_jobs_run_with_a_fast_log() {
        jobs_with_requests(true);
    }

    fn jobs_with_requests(fast_log: bool) {
        let (mut a, mut devs) = make(2, &[7, 7, 7, 7, 7]);
        for d in a.pool.chunks[0].members.clone() {
            a.pool.drives[d.drive as usize].fast = fast_log;
        }
        assert_eq!(a.log_is_fast(), fast_log);
        let model = Arc::new(Mutex::new(Model::default()));
        scribble(&mut a, &mut model.lock().unwrap(), &mut Rng::new(90), 300);
        // Enough written in a row, where the requests will land, that
        // every job has batches after its first to let them in.
        let mut rng = Rng::new(95);
        for slot in 0..12 {
            let off = slot * (a.size() / 12) / (1 << 20) * (1 << 20);
            let mut data = vec![0u8; 16 << 20];
            rng.fill(&mut data);
            a.write(off, &data).unwrap();
            model.lock().unwrap().write(off, &data);
        }
        a.flush().unwrap();

        // A scrub.
        let calls = chatter(&mut a, &model, 91);
        let report = a.scrub();
        assert!(*calls.lock().unwrap() > 3, "scrub let nothing in");
        assert_eq!((report.repaired, report.lost.len()), (Stats::default(), 0));
        settled(&mut a, &model);

        // A drive replaced.
        a.fail_drive(1);
        let calls = chatter(&mut a, &model, 92);
        let new = Arc::new(MemDev::new(drive_bytes(7)));
        a.replace(1, new.clone()).unwrap();
        devs[1] = new;
        assert!(*calls.lock().unwrap() > 3, "the rebuild let nothing in");
        settled(&mut a, &model);
        for (x, y) in [(1, 1), (0, 1), (1, 4), (2, 3)] {
            let (mut b, _) = fork(&mut a, &devs);
            b.fail_drive(x);
            b.fail_drive(y);
            model.lock().unwrap().check(&mut b);
        }

        // A drive added: slabs moved, chunks repacked, the pool grown.
        let size = a.size();
        let new = Arc::new(MemDev::new(drive_bytes(7)));
        a.add(new.clone()).unwrap();
        devs.push(new);
        let calls = chatter(&mut a, &model, 93);
        let (moves, widened, _) = a.rebalance(|_| ()).unwrap();
        assert!(moves > 0 && widened > 0 && *calls.lock().unwrap() > 10);
        assert!(a.size() > size);
        settled(&mut a, &model);
        for (x, y) in [(5, 5), (0, 5), (1, 2), (3, 4)] {
            let (mut b, _) = fork(&mut a, &devs);
            b.fail_drive(x);
            b.fail_drive(y);
            model.lock().unwrap().check(&mut b);
        }

        // A drive taken out.
        let fits = a.size_without(0).unwrap();
        a.shrink(fits).unwrap();
        model.lock().unwrap().0.retain(|n, _| n * BLOCK < fits);
        let calls = chatter(&mut a, &model, 94);
        a.remove(0, |_| ()).unwrap();
        assert!(*calls.lock().unwrap() > 10);
        is_out(&a, 0);
        settled(&mut a, &model);
        drop(a);
        let mut b = Array::assemble(devs[1..].to_vec()).unwrap();
        for (x, y) in [(1, 2), (3, 5), (4, 4)] {
            let (mut c, _) = fork(&mut b, &devs);
            c.fail_drive(x);
            c.fail_drive(y);
            model.lock().unwrap().check(&mut c);
        }
    }

    #[test]
    fn what_is_discarded_while_a_chunk_is_repacked_stays_discarded() {
        let (mut a, _devs) = make(2, &[7, 7, 7, 7, 7]);
        let mut rng = Rng::new(96);
        let slots: Vec<u64> = (0..12).map(|i| i * (a.size() / 12) / (1 << 20) * (1 << 20)).collect();
        for &off in &slots {
            let mut data = vec![0u8; 16 << 20];
            rng.fill(&mut data);
            a.write(off, &data).unwrap();
        }
        a.flush().unwrap();
        a.add(Arc::new(MemDev::new(drive_bytes(7)))).unwrap();
        while let Some((chunk, member, to)) = a.pool().level_move() {
            a.move_slab(chunk, member, to).unwrap();
        }
        // Everything is discarded the second time the repacking lets
        // a request in: part of a chunk has been copied by then.
        let mut calls = 0;
        a.set_breather(Some(Box::new(move |a| {
            calls += 1;
            if calls == 2 {
                a.discard(0, a.size()).unwrap();
            }
        })));
        assert!(a.widen().unwrap() > 0);
        a.set_breather(None);
        let mut buf = vec![1u8; 16 << 20];
        for &off in &slots {
            a.read(off, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0), "what was at {off} is back");
        }
        assert_eq!(a.scrub().stripes, 0);
    }

    #[test]
    fn the_log_moves_to_fast_drives_when_there_are_enough() {
        let (mut a, mut devs, mut model) = mixed(97, 80);
        let log_on = |a: &Array<Arc<MemDev>>| -> Vec<DriveId> {
            let mut on: Vec<DriveId> = a.pool().chunks[0].members.iter().map(|m| m.drive).collect();
            on.sort_unstable();
            on
        };
        assert_eq!(log_on(&a), [0, 1, 2]);
        for n in 0..3 {
            let new = Arc::new(MemDev::new(drive_bytes(2)));
            assert_eq!(a.add_as(new.clone(), true), Ok(6 + n));
            devs.push(new);
            a.rebalance(|_| ()).unwrap();
            // Two fast drives would leave a copy on a slow one.
            assert_eq!(log_on(&a), if n < 2 { [0, 1, 2] } else { [6, 7, 8] }, "with {} fast", n + 1);
        }
        scribble(&mut a, &mut model, &mut Rng::new(98), 100);
        // Unflushed in place, but in the log: the next start reads it
        // from the fast drives, any two of which may be gone.
        a.close_open().unwrap();
        a.sync_log().unwrap();
        for gone in [vec![], vec![6, 7], vec![7, 8], vec![0, 8]] {
            // Opened without them: the log is read from what is left.
            let here = devs.iter().enumerate().filter(|(i, _)| !gone.contains(i));
            let devs: Devs = here.map(|(_, d)| Arc::new(d.fork())).collect();
            let mut b = Array::assemble(devs).unwrap();
            assert!(b.pool().drives[6..].iter().all(|d| d.fast) && !b.pool().drives[0].fast);
            assert_eq!(log_on(&b), [6, 7, 8]);
            model.check(&mut b);
        }
        assert_eq!(a.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_new_pool_on_used_drives_starts_empty() {
        let (mut a, devs, model) = mixed(28, 60);
        a.set_log_limit(2 << 20).unwrap();
        drop(a);
        let mut b = make_on(2, 0xB0B, &devs);
        let mut buf = vec![1u8; B];
        for n in model.0.keys() {
            b.read(n * BLOCK, &mut buf).unwrap();
            assert!(buf.iter().all(|&x| x == 0), "block {n} of the old pool shows through");
        }
        assert_eq!(b.scrub().stripes, 0);
        let mut fresh = Model::default();
        scribble(&mut b, &mut fresh, &mut Rng::new(29), 40);
        b.flush().unwrap();
        drop(b);
        let mut c = Array::assemble(devs.clone()).unwrap();
        assert_eq!(c.pool().id, 0xB0B);
        fresh.check(&mut c);
        assert_eq!(c.scrub().repaired, Stats::default());
    }

    #[test]
    fn a_pool_without_a_log_is_refused() {
        let sizes = [drive_bytes(2); 3];
        let mut pool = Pool::new(Policy::default(), &sizes).unwrap();
        pool.fill();
        let devs: Devs = sizes.iter().map(|&s| Arc::new(MemDev::new(s))).collect();
        assert!(matches!(Array::create(pool, devs), Err(Error::NoLog)));
    }

    #[test]
    fn single_parity_and_mirrors() {
        // 4, 4 and 2 slabs less the log, one parity: width 3, then 2.
        let (mut a, devs) = make(1, &[4, 4, 2]);
        let mut widths: Vec<usize> = a.data_chunks().iter().map(|&id| a.chunk(id).1.width).collect();
        widths.dedup();
        assert_eq!(widths, [3, 2]);
        let mut model = Model::default();
        scribble(&mut a, &mut model, &mut Rng::new(20), 150);
        model.check(&mut a);
        for d in 0..3 {
            let (mut b, _) = fork(&mut a, &devs);
            b.fail_drive(d);
            model.check(&mut b);
        }
        a.fail_drive(0);
        a.replace(0, Arc::new(MemDev::new(drive_bytes(4)))).unwrap();
        a.fail_drive(1);
        model.check(&mut a);
    }
}
