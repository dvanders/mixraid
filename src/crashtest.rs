//! Power cuts at every point of a workload.
//!
//! One run: a fixed sequence of small writes, whole-stripe writes,
//! discards and flushes on drives with write caches, with the power cut
//! at the `n`th drive operation. Each drive then keeps a random part of what it had
//! not flushed, the array is put back together, and it must show
//!
//! - for every block, the contents it had at the last flush that
//!   returned, or one of those written to it since: what any disk with a
//!   write cache promises;
//! - a clean scrub: no checksum error, no parity that disagrees with its
//!   data, which is the write hole;
//! - no repair made by a read either: a repair is redundancy spent.
//!
//! The run is repeated for every `n` until the workload finishes with
//! the power still on, with all drives present and with one and two
//! drives already gone.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::alloc::{DriveId, DriveState, Policy, Pool};
use crate::array::{Array, Stats};
use crate::dev::{Dev, Fuse, MemDev};
use crate::geom::Shape;
use crate::layout::{BLOCK, RESERVED_HEAD, RESERVED_TAIL, SLAB};
use crate::testutil::Rng;

const B: usize = BLOCK as usize;
/// Slabs per drive. The log takes one from each of the first three,
/// leaving chunks of width 5 and 4.
const DRIVES: [u64; 5] = [4, 4, 4, 3, 2];
/// Small enough that the log fills and restarts every few writes.
const LOG_BYTES: u64 = 1 << 20;
const OPS: usize = 26;

type Devs = Vec<Arc<MemDev>>;

fn pool() -> Pool {
    let sizes: Vec<u64> = DRIVES.iter().map(|n| n * SLAB + RESERVED_HEAD + RESERVED_TAIL).collect();
    let mut pool = Pool::new(Policy::default(), &sizes).unwrap().with_id(0xC0FFEE);
    pool.alloc_log(1).unwrap();
    pool.fill();
    pool
}

fn present(devs: &Devs, gone: &[DriveId]) -> Devs {
    devs.iter()
        .enumerate()
        .filter(|(i, _)| !gone.contains(&(*i as DriveId)))
        .map(|(_, d)| d.clone())
        .collect()
}

#[derive(Clone)]
struct Run {
    devs: Devs,
    /// Block number -> what it may hold: its contents at the last flush
    /// (zeros if never written), then everything written to it since.
    allowed: BTreeMap<u64, Vec<Vec<u8>>>,
    log_resets: u64,
    /// Whole-stripe and other writes the workload made.
    whole: usize,
    partial: usize,
    /// Whether the power went before the workload ended.
    lost_power: bool,
}

impl Run {
    fn wrote(&mut self, off: u64, data: &[u8]) {
        for (i, blk) in data.chunks(B).enumerate() {
            self.allowed
                .entry(off / BLOCK + i as u64)
                .or_insert_with(|| vec![vec![0u8; B]])
                .push(blk.to_vec());
        }
    }

    fn flushed(&mut self) {
        for versions in self.allowed.values_mut() {
            versions.drain(..versions.len() - 1);
        }
    }
}

/// The same drives with chunks only four wide: drive 4 keeps two free
/// slabs, and no chunk has a slab there.
fn roomy_pool() -> Pool {
    let sizes: Vec<u64> = DRIVES.iter().map(|n| n * SLAB + RESERVED_HEAD + RESERVED_TAIL).collect();
    let policy = Policy { max_width: 4, ..Policy::default() };
    let mut pool = Pool::new(policy, &sizes).unwrap().with_id(0xC0FFEE);
    pool.alloc_log(1).unwrap();
    pool.fill();
    pool
}

/// Runs the workload with the power cut at drive operation `cut`.
fn run(seed: u64, cut: Option<i64>, gone: &[DriveId]) -> Run {
    run_on(pool(), seed, cut, gone)
}

fn run_on(pool: Pool, seed: u64, cut: Option<i64>, gone: &[DriveId]) -> Run {
    let fuse = Fuse::new();
    let devs: Devs =
        pool.drives.iter().map(|d| Arc::new(MemDev::volatile(d.bytes, fuse.clone()))).collect();
    let mut a = Array::create(pool.clone(), devs.clone()).unwrap();
    a.set_log_limit(LOG_BYTES).unwrap();
    for &d in gone {
        a.fail_drive(d);
    }
    let shapes: Vec<Shape> = pool.chunks.iter().filter_map(Shape::of).collect();
    let mut rng = Rng::new(seed);
    let mut run =
        Run { devs, allowed: BTreeMap::new(), log_resets: 0, whole: 0, partial: 0, lost_power: false };
    if let Some(n) = cut {
        fuse.arm(n);
    }
    for _ in 0..OPS {
        let kind = rng.below(100);
        if kind < 15 {
            match a.flush() {
                Ok(()) => run.flushed(),
                Err(_) if fuse.tripped() => break,
                Err(e) => panic!("a flush failed with the power on: {e:?}"),
            }
            continue;
        }
        // The first few stripes of each chunk, so that writes overlap.
        let n = rng.below(shapes.len() as u64) as usize;
        let start = a.map().start_of(n);
        if kind < 25 {
            // Whole stripes, so that all of the range reads as zeros.
            let sb = shapes[n].stripe_bytes();
            let (off, len) = (start + rng.below(4) * sb, (1 + rng.below(2)) * sb);
            match a.discard(off, len) {
                Ok(_) => run.wrote(off, &vec![0u8; len as usize]),
                Err(_) if fuse.tripped() => {
                    run.wrote(off, &vec![0u8; len as usize]);
                    break;
                }
                Err(e) => panic!("a discard failed with the power on: {e:?}"),
            }
            continue;
        }
        let (off, len) = if kind < 55 {
            run.whole += 1;
            let sb = shapes[n].stripe_bytes();
            (start + rng.below(4) * sb, (1 + rng.below(3)) * sb)
        } else {
            run.partial += 1;
            (start + rng.below(90) * BLOCK, (1 + rng.below(40)) * BLOCK)
        };
        let mut data = vec![0u8; len as usize];
        rng.fill(&mut data);
        match a.write(off, &data) {
            Ok(()) => run.wrote(off, &data),
            // With the power off reads fail too, so the write may be
            // refused as lost data before it reaches the log. Part of
            // it may have landed all the same.
            Err(_) if fuse.tripped() => {
                run.wrote(off, &data);
                break;
            }
            Err(e) => panic!("a write failed with the power on: {e:?}"),
        }
    }
    if !fuse.tripped() && a.flush().is_ok() {
        run.flushed();
    }
    run.log_resets = a.log_resets;
    drop(a);
    // If the power is off, what each drive had not flushed it may lose.
    run.lost_power = fuse.tripped();
    fuse.disarm();
    if run.lost_power {
        for (i, d) in run.devs.iter().enumerate() {
            d.crash(seed ^ (cut.unwrap_or(0) as u64) << 8 ^ i as u64);
        }
    }
    run
}

/// Checks a reassembled array against what the run allows.
fn verify(a: &mut Array<Arc<MemDev>>, run: &Run, what: &str) {
    let mut buf = vec![0u8; B];
    for (&n, versions) in &run.allowed {
        a.read(n * BLOCK, &mut buf).unwrap_or_else(|e| panic!("{what}: block {n}: {e:?}"));
        assert!(
            versions.contains(&buf),
            "{what}: block {n} is none of the {} things it may be",
            versions.len()
        );
    }
}

/// Scrub finds nothing, and no read before it had anything to repair.
fn clean(a: &mut Array<Arc<MemDev>>, what: &str) {
    let report = a.scrub();
    assert!(report.lost.is_empty(), "{what}: scrub lost {:?}", report.lost);
    assert_eq!(report.repaired, Stats::default(), "{what}: scrub had repairs to make");
    assert_eq!(a.stats, Stats::default(), "{what}: reads had repairs to make");
}

fn reopen(run: &Run, gone: &[DriveId]) -> Array<Arc<MemDev>> {
    Array::assemble(present(&run.devs, gone)).expect("the array opens after a power cut")
}

/// Every cut point of the workload, with `gone` drives missing
/// throughout. Returns how many cut points there were.
fn every_cut(seed: u64, gone: &[DriveId]) -> i64 {
    every_cut_of(&pool(), seed, gone)
}

/// The usual pool with the drives that hold the log marked fast: a
/// flush then stops at the log, and blocks wait across flushes.
fn fast_log_pool() -> Pool {
    let mut pool = pool();
    let log: Vec<DriveId> = pool.chunks[0].members.iter().map(|m| m.drive).collect();
    for d in log {
        pool.drives[d as usize].fast = true;
    }
    pool
}

fn every_cut_of(pool: &Pool, seed: u64, gone: &[DriveId]) -> i64 {
    let mut cut = 1;
    loop {
        let run = run_on(pool.clone(), seed, Some(cut), gone);
        let what = format!("seed {seed}, cut {cut}, drives gone {gone:?}");
        let mut a = reopen(&run, gone);
        verify(&mut a, &run, &what);
        clean(&mut a, &what);

        // With everything consistent, any two more failures are fine.
        if gone.is_empty() && cut % 5 == 0 {
            let n = DRIVES.len() as i64;
            let (x, y) = ((cut % n) as DriveId, ((cut / n + 1 + cut) % n) as DriveId);
            a.fail_drive(x);
            a.fail_drive(y);
            verify(&mut a, &run, &format!("{what}, then drives {x} and {y} lost"));
        }
        if !run.lost_power {
            eprintln!(
                "seed {seed}, drives gone {gone:?}: {cut} cut points, {} whole-stripe and {} other writes",
                run.whole, run.partial
            );
            return cut;
        }
        cut += 1;
    }
}

#[test]
fn the_workload_itself() {
    let run = run(1, None, &[]);
    assert!(!run.lost_power);
    assert!(run.whole >= 3 && run.partial >= 3, "{} whole, {} other", run.whole, run.partial);
    assert!(run.log_resets >= 2, "the log should fill and restart: {}", run.log_resets);
    assert!(run.allowed.values().all(|v| v.len() == 1), "the last flush settled everything");
    let mut a = reopen(&run, &[]);
    verify(&mut a, &run, "no power cut");
    clean(&mut a, "no power cut");
}

#[test]
fn power_cut_at_every_step() {
    let cuts = every_cut(1, &[]);
    assert!(cuts > 150, "only {cuts} cut points");
}

#[test]
fn power_cut_at_every_step_another_workload() {
    every_cut(2, &[]);
}

#[test]
fn power_cut_at_every_step_a_third_workload() {
    every_cut(7, &[]);
}

#[test]
fn power_cut_at_every_step_with_the_log_on_fast_drives() {
    let cuts = every_cut_of(&fast_log_pool(), 1, &[]);
    assert!(cuts > 100, "only {cuts} cut points");
    every_cut_of(&fast_log_pool(), 5, &[]);
}

#[test]
fn power_cut_with_the_log_on_fast_drives_and_two_drives_gone() {
    // One of the log's drives and one other.
    every_cut_of(&fast_log_pool(), 6, &[1, 4]);
}

#[test]
fn power_cut_with_one_drive_gone() {
    every_cut(3, &[1]);
}

#[test]
fn power_cut_with_two_drives_gone() {
    // Drives 0 and 2 hold two of the three log copies.
    every_cut(4, &[0, 2]);
}

#[test]
fn power_cut_again_during_recovery() {
    // Cut the power at each of the first operations of the recovery
    // that follows a cut in the middle of the workload.
    let gone: [DriveId; 0] = [];
    for cut in (40..600).step_by(37) {
        let first = run(5, Some(cut), &gone);
        if !first.lost_power {
            break;
        }
        for again in 1..40 {
            // Copies of the drives as the first cut left them, on a
            // power switch of their own.
            let fuse = Fuse::new();
            let run = Run {
                devs: first.devs.iter().map(|d| Arc::new(d.fork_on(fuse.clone()))).collect(),
                ..first.clone()
            };
            fuse.arm(again);
            let opened = Array::assemble(present(&run.devs, &gone));
            let tripped = fuse.tripped();
            drop(opened);
            fuse.disarm();
            if tripped {
                for (i, d) in run.devs.iter().enumerate() {
                    d.crash(again as u64 * 31 + i as u64);
                }
            }
            let what = format!("cut {cut}, then cut {again} in recovery");
            let mut a = reopen(&run, &gone);
            verify(&mut a, &run, &what);
            clean(&mut a, &what);
        }
    }
}

#[test]
fn power_cut_during_a_rebuild() {
    // The workload with drive 2 gone, then a new drive in its place,
    // with the power cut at every third operation of the rebuild.
    let gone = [2];
    let base = run(6, None, &gone);
    let size = base.devs[2].size();
    let mut cut = 1;
    loop {
        let fuse = Fuse::new();
        let mut devs: Devs = present(&base.devs, &gone)
            .iter()
            .map(|d| Arc::new(d.fork_on(fuse.clone())))
            .collect();
        let new = Arc::new(MemDev::volatile(size, fuse.clone()));
        let mut a = Array::assemble(devs.clone()).unwrap();
        fuse.arm(cut);
        let _ = a.replace(2, new.clone());
        drop(a);
        let lost_power = fuse.tripped();
        fuse.disarm();
        devs.push(new);
        if lost_power {
            for (i, d) in devs.iter().enumerate() {
                d.crash(cut as u64 * 131 + i as u64);
            }
        }

        let what = format!("rebuild cut at {cut}");
        let mut a = Array::assemble(devs.clone()).expect("the array opens after a power cut");
        match a.pool().drives[2].state {
            // The cut came before the pool had taken the new drive.
            DriveState::Missing => {
                let again = Arc::new(MemDev::volatile(size, fuse.clone()));
                a.replace(2, again).unwrap();
            }
            DriveState::Rebuilding => {
                a.resume_rebuilds().unwrap();
            }
            DriveState::Ok => assert!(!lost_power || cut > 10, "{what}: trusted too soon"),
            DriveState::Removed => panic!("{what}: nobody took it out"),
        }
        assert_eq!(a.pool().drives[2].state, DriveState::Ok);
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        // The rebuilt drive carries its share: two others may go.
        a.fail_drive(0);
        a.fail_drive(1);
        verify(&mut a, &base, &format!("{what}, then drives 0 and 1 lost"));
        if !lost_power {
            eprintln!("rebuild: {cut} cut points, every third tried");
            assert!(cut > 50);
            return;
        }
        cut += 3;
    }
}

#[test]
fn power_cut_during_a_slab_move() {
    // The workload, then a slab of chunk 1 moved to drive 4, with the
    // power cut at every third operation of the move.
    let base = run_on(roomy_pool(), 9, None, &[]);
    let chunk = 1;
    let from = roomy_pool().chunks[chunk as usize].members[0];
    let mut cut = 1;
    let (mut before, mut after) = (0, 0);
    loop {
        let fuse = Fuse::new();
        let devs: Devs = base.devs.iter().map(|d| Arc::new(d.fork_on(fuse.clone()))).collect();
        let mut a = Array::assemble(devs.clone()).unwrap();
        fuse.arm(cut);
        let _ = a.move_slab(chunk, 0, 4);
        drop(a);
        let lost_power = fuse.tripped();
        fuse.disarm();
        if lost_power {
            for (i, d) in devs.iter().enumerate() {
                d.crash(cut as u64 * 211 + i as u64);
            }
        }

        let what = format!("move cut at {cut}");
        let mut a = Array::assemble(devs.clone()).expect("the array opens after a power cut");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        // Either map is whole: the slab is where it was, or it has moved.
        let now = a.pool().chunks[chunk as usize].members[0];
        if now == from {
            before += 1;
            a.move_slab(chunk, 0, 4).unwrap();
            verify(&mut a, &base, &what);
            clean(&mut a, &what);
        } else {
            after += 1;
        }
        assert_eq!(a.pool().chunks[chunk as usize].members[0].drive, 4);
        a.fail_drive(1);
        a.fail_drive(2);
        verify(&mut a, &base, &format!("{what}, then drives 1 and 2 lost"));
        if !lost_power {
            eprintln!("move: {cut} cut points, every third tried; {before} left it, {after} moved it");
            assert!(before > 5 && after > 0);
            return;
        }
        cut += 3;
    }
}

#[test]
fn power_cut_while_a_drive_is_added() {
    // The workload, then a sixth drive: taken in, levelled into and
    // made chunks of, with the power cut at every seventh operation.
    let base = run(11, None, &[]);
    let size = reopen(&base, &[]).size();
    let mut cut = 1;
    let (mut unknown, mut known, mut grown) = (0, 0, 0);
    loop {
        let fuse = Fuse::new();
        let mut devs: Devs = base.devs.iter().map(|d| Arc::new(d.fork_on(fuse.clone()))).collect();
        let new = Arc::new(MemDev::volatile(4 * SLAB + RESERVED_HEAD + RESERVED_TAIL, fuse.clone()));
        let mut a = Array::assemble(devs.clone()).unwrap();
        devs.push(new.clone());
        fuse.arm(cut);
        let _ = a.add(new.clone()).and_then(|_| a.rebalance(|_| ()));
        drop(a);
        let lost_power = fuse.tripped();
        fuse.disarm();
        if lost_power {
            for (i, d) in devs.iter().enumerate() {
                d.crash(cut as u64 * 223 + i as u64);
            }
        }

        // The new drive is offered with the others; the pool takes it
        // if its map knows it.
        let what = format!("add cut at {cut}");
        let mut a = Array::assemble(devs.clone()).expect("the array opens after a power cut");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        assert!(a.pool().drives.iter().all(|d| d.state == DriveState::Ok), "{what}: a drive was given up");
        match (a.member(&new), a.size() > size) {
            (None, false) => {
                unknown += 1;
                assert_eq!(a.pool().drives.len(), 5, "{what}");
                a.add(new.clone()).unwrap();
            }
            (Some(5), false) => known += 1,
            (Some(5), true) => grown += 1,
            other => panic!("{what}: {other:?}"),
        }
        // Asked again, it finishes.
        a.rebalance(|_| ()).unwrap();
        assert!(a.size() > size, "{what}");
        assert_eq!(a.rebalance(|_| ()), Ok((0, 0, 0)), "{what}");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        // The new space takes writes, and two drives may go.
        let mut data = vec![0u8; 40 * B];
        Rng::new(cut as u64).fill(&mut data);
        a.write(size - 20 * BLOCK, &data).unwrap();
        a.flush().unwrap();
        let (x, y) = ((cut % 6) as DriveId, ((cut / 6 + 1 + cut) % 6) as DriveId);
        a.fail_drive(x);
        a.fail_drive(y);
        let mut got = vec![0u8; data.len()];
        a.read(size - 20 * BLOCK, &mut got).unwrap();
        assert!(got == data, "{what}, then drives {x} and {y} lost");
        if !lost_power {
            eprintln!(
                "add: {cut} cut points, every seventh tried; drive unknown {unknown}, known {known}, pool grown {grown}"
            );
            assert!(unknown > 0 && known > 5 && grown > 0);
            return;
        }
        cut += 7;
    }
}

#[test]
fn power_cut_while_chunks_are_widened() {
    // The workload on five drives of six slabs, a sixth drive taken
    // in and free space levelled; then the chunks of width five are
    // repacked into chunks of width six, with the power cut at every
    // third operation of that.
    let sizes = vec![6 * SLAB + RESERVED_HEAD + RESERVED_TAIL; 5];
    let mut pool = Pool::new(Policy::default(), &sizes).unwrap().with_id(0xC0FFEE);
    pool.alloc_log(1).unwrap();
    pool.fill();
    let base = run_on(pool, 13, None, &[]);
    let size = reopen(&base, &[]).size();
    let mut levelled: Devs = base.devs.iter().map(|d| Arc::new(d.fork())).collect();
    {
        let mut a = Array::assemble(levelled.clone()).unwrap();
        let new = Arc::new(MemDev::volatile(sizes[0], Fuse::new()));
        a.add(new.clone()).unwrap();
        levelled.push(new);
        while let Some((chunk, member, to)) = a.pool().level_move() {
            a.move_slab(chunk, member, to).unwrap();
        }
        a.flush().unwrap();
    }
    for d in &levelled {
        d.flush().unwrap();
    }
    let mut cut = 1;
    let (mut before, mut partly, mut done) = (0, 0, 0);
    loop {
        let fuse = Fuse::new();
        let devs: Devs = levelled.iter().map(|d| Arc::new(d.fork_on(fuse.clone()))).collect();
        let mut a = Array::assemble(devs.clone()).unwrap();
        assert!(a.pool().is_plain());
        fuse.arm(cut);
        let widened = a.widen();
        drop(a);
        let lost_power = fuse.tripped();
        fuse.disarm();
        if lost_power {
            for (i, d) in devs.iter().enumerate() {
                d.crash(cut as u64 * 227 + i as u64);
            }
        }

        let what = format!("widen cut at {cut}");
        let mut a = Array::assemble(devs.clone()).expect("the array opens after a power cut");
        assert_eq!(a.size(), size, "{what}: widening changes no address");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        let states: Vec<_> = a.pool().drives.iter().map(|d| d.state).collect();
        assert!(states.iter().all(|&s| s == DriveState::Ok), "{what}: a drive was given up: {states:?}");
        // No chunk is left that is neither in use nor free.
        for c in &a.pool().chunks {
            assert!(c.pieces() == 0 || a.pool().pieces_used(c.id) > 0, "{what}: chunk {} is in limbo", c.id);
        }
        let wide = a.pool().table.iter().filter(|e| a.pool().chunks[e.0 as usize].width() == 6).count();
        match wide {
            0 => before += 1,
            n if n < a.pool().table.len() / 2 => partly += 1,
            _ => done += 1,
        }
        // Asked again, it finishes, and the room gained is used.
        a.rebalance(|_| ()).unwrap();
        assert!(a.size() > size, "{what}");
        assert_eq!(a.rebalance(|_| ()), Ok((0, 0, 0)), "{what}");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        let (x, y) = ((cut % 6) as DriveId, ((cut / 6 + 1 + cut) % 6) as DriveId);
        a.fail_drive(x);
        a.fail_drive(y);
        verify(&mut a, &base, &format!("{what}, then drives {x} and {y} lost"));
        if !lost_power {
            assert!(widened.unwrap() > 1);
            eprintln!(
                "widen: {cut} cut points, every third tried; none repacked {before}, some {partly}, most {done}"
            );
            assert!(before > 0 && partly > 0 && done > 0);
            return;
        }
        cut += 3;
    }
}

#[test]
fn power_cut_while_a_drive_is_taken_out() {
    // The workload on three chunks across six drives, with room to
    // spare; then drive 0, which holds a slab of every chunk and of
    // the log, is taken out, with the power cut at every third
    // operation of that.
    let sizes = vec![6 * SLAB + RESERVED_HEAD + RESERVED_TAIL; 6];
    let mut pool = Pool::new(Policy::default(), &sizes).unwrap().with_id(0xC0FFEE);
    pool.alloc_log(1).unwrap();
    for _ in 0..3 {
        pool.alloc_chunk().unwrap();
    }
    let base = run_on(pool, 17, None, &[]);
    let mut cut = 1;
    let (mut there, mut out) = (0, 0);
    loop {
        let fuse = Fuse::new();
        let devs: Devs = base.devs.iter().map(|d| Arc::new(d.fork_on(fuse.clone()))).collect();
        let mut a = Array::assemble(devs.clone()).unwrap();
        fuse.arm(cut);
        let removed = a.remove(0, |_| ());
        drop(a);
        let lost_power = fuse.tripped();
        fuse.disarm();
        if lost_power {
            for (i, d) in devs.iter().enumerate() {
                d.crash(cut as u64 * 229 + i as u64);
            }
        }

        let what = format!("remove cut at {cut}");
        let mut a = Array::assemble(devs.clone()).expect("the array opens after a power cut");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        let states: Vec<_> = a.pool().drives.iter().map(|d| d.state).collect();
        assert!(states[1..].iter().all(|&s| s == DriveState::Ok), "{what}: {states:?}");
        for c in &a.pool().chunks {
            assert!(c.pieces() == 0 || a.pool().pieces_used(c.id) > 0, "{what}: chunk {} is in limbo", c.id);
        }
        // Asked again, it finishes.
        match states[0] {
            DriveState::Ok => {
                there += 1;
                a.remove(0, |_| ()).unwrap();
            }
            DriveState::Removed => {
                out += 1;
                // The pool may not have grown into the room yet.
                a.rebalance(|_| ()).unwrap();
            }
            other => panic!("{what}: drive 0 is {other:?}"),
        }
        assert_eq!(a.pool().drives[0].state, DriveState::Removed, "{what}");
        assert!(a.pool().chunks.iter().all(|c| c.members.iter().all(|m| m.drive != 0)), "{what}");
        verify(&mut a, &base, &what);
        clean(&mut a, &what);
        let (x, y) = (1 + (cut % 5) as DriveId, 1 + ((cut / 5 + 1 + cut) % 5) as DriveId);
        a.fail_drive(x);
        a.fail_drive(y);
        verify(&mut a, &base, &format!("{what}, then drives {x} and {y} lost"));
        // The log is where a restart looks for it: a write that was
        // flushed survives a power cut that loses what was in place.
        let mut data = vec![0u8; 24 * B];
        Rng::new(cut as u64).fill(&mut data);
        a.write(7 * BLOCK, &data).unwrap();
        a.flush().unwrap();
        drop(a);
        for (i, d) in devs.iter().enumerate() {
            d.crash(cut as u64 * 233 + i as u64);
        }
        let mut a = Array::assemble(devs[1..].to_vec()).expect("the array opens without the drive");
        let mut got = vec![0u8; data.len()];
        a.read(7 * BLOCK, &mut got).unwrap();
        assert!(got == data, "{what}: a flushed write was lost with the log moved");
        if !lost_power {
            assert!(removed.unwrap() > 3);
            eprintln!("remove: {cut} cut points, every third tried; still in {there}, out {out}");
            assert!(there > 5 && out > 0);
            return;
        }
        cut += 3;
    }
}
