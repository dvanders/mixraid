//! What the core needs from a drive, and a drive in memory for tests
//! that can fail the ways real ones do, power cuts included.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use crate::layout::BLOCK;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoError;

/// A drive. Offsets and lengths are whole blocks. A write is durable
/// only once a later `flush` has returned.
pub trait Dev: Sync {
    fn size(&self) -> u64;
    /// Whether it pays to use several of these drives at once, each
    /// from its own thread. Not for the drives in memory, whose tests
    /// count operations in order.
    fn parallel(&self) -> bool {
        false
    }
    fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), IoError>;
    fn write(&self, off: u64, buf: &[u8]) -> Result<(), IoError>;
    fn flush(&self) -> Result<(), IoError>;
}

impl<T: Dev + Send + ?Sized> Dev for Arc<T> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn parallel(&self) -> bool {
        (**self).parallel()
    }
    fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), IoError> {
        (**self).read(off, buf)
    }
    fn write(&self, off: u64, buf: &[u8]) -> Result<(), IoError> {
        (**self).write(off, buf)
    }
    fn flush(&self) -> Result<(), IoError> {
        (**self).flush()
    }
}

const B: usize = BLOCK as usize;

/// The power switch shared by the drives of one test machine. Armed with
/// `n`, the `n`th write or flush from now is cut short and everything
/// after it fails, reads too.
pub struct Fuse(AtomicI64);

enum Tick {
    Run,
    Cut,
    Dead,
}

impl Fuse {
    pub fn new() -> Arc<Fuse> {
        Arc::new(Fuse(AtomicI64::new(i64::MAX)))
    }

    pub fn arm(&self, n: i64) {
        assert!(n >= 1);
        self.0.store(n, Ordering::SeqCst);
    }

    pub fn disarm(&self) {
        self.0.store(i64::MAX, Ordering::SeqCst);
    }

    /// Whether the power has gone.
    pub fn tripped(&self) -> bool {
        self.0.load(Ordering::SeqCst) <= 0
    }

    fn tick(&self) -> Tick {
        if self.0.load(Ordering::SeqCst) == i64::MAX {
            return Tick::Run;
        }
        match self.0.fetch_sub(1, Ordering::SeqCst) {
            r if r > 1 => Tick::Run,
            1 => Tick::Cut,
            _ => Tick::Dead,
        }
    }
}

#[derive(Clone, Default)]
struct Inner {
    /// What reads see.
    view: HashMap<u64, Box<[u8]>>,
    /// What would survive a power cut now (volatile drives only).
    durable: HashMap<u64, Box<[u8]>>,
    /// Writes since the last flush, in order (volatile drives only).
    pending: Vec<(u64, Box<[u8]>)>,
    unreadable: HashSet<u64>,
    drop_writes: bool,
    /// Writes and flushes are refused: the drive is dying.
    fail_writes: bool,
    /// Blocks that cannot be written: sectors past remapping.
    unwritable: HashSet<u64>,
    writes: u64,
}

/// A sparse drive in memory. Unwritten blocks read as zeros.
pub struct MemDev {
    size: u64,
    /// With a volatile write cache, unflushed writes can be lost.
    volatile: bool,
    fuse: Option<Arc<Fuse>>,
    inner: Mutex<Inner>,
}

impl MemDev {
    /// A drive whose writes are durable at once and that never loses
    /// power.
    pub fn new(size: u64) -> MemDev {
        MemDev { size, volatile: false, fuse: None, inner: Mutex::default() }
    }

    /// A drive with a write cache, on a machine whose power can be cut.
    pub fn volatile(size: u64, fuse: Arc<Fuse>) -> MemDev {
        MemDev { size, volatile: true, fuse: Some(fuse), inner: Mutex::default() }
    }

    /// An independent copy of this drive as it is now.
    pub fn fork(&self) -> MemDev {
        MemDev {
            size: self.size,
            volatile: self.volatile,
            fuse: self.fuse.clone(),
            inner: Mutex::new(self.inner.lock().unwrap().clone()),
        }
    }

    /// A copy of this drive on another machine's power switch.
    pub fn fork_on(&self, fuse: Arc<Fuse>) -> MemDev {
        MemDev { fuse: Some(fuse), ..self.fork() }
    }

    /// The power cut as the drive lived it: each unflushed block write
    /// independently made it to the platter or did not.
    pub fn crash(&self, seed: u64) {
        let mut g = self.inner.lock().unwrap();
        let mut x = seed | 1;
        let pending = std::mem::take(&mut g.pending);
        for (n, data) in pending {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if x & 0x100 != 0 {
                g.durable.insert(n, data);
            }
        }
        g.view = g.durable.clone();
    }

    /// Silent corruption: flips the byte at `off`.
    pub fn corrupt(&self, off: u64) {
        let mut g = self.inner.lock().unwrap();
        let at = (off % BLOCK) as usize;
        g.view.entry(off / BLOCK).or_insert_with(|| vec![0u8; B].into())[at] ^= 0xff;
        if self.volatile {
            g.durable.entry(off / BLOCK).or_insert_with(|| vec![0u8; B].into())[at] ^= 0xff;
        }
    }

    /// A latent sector error: reads of the block at `off` fail until it
    /// is written again.
    pub fn set_unreadable(&self, off: u64) {
        self.inner.lock().unwrap().unreadable.insert(off / BLOCK);
    }

    /// Lost writes: while set, writes report success and store nothing.
    /// The drive refuses every write and flush from now on, or stops
    /// refusing them.
    pub fn set_fail_writes(&self, on: bool) {
        self.inner.lock().unwrap().fail_writes = on;
    }

    /// The block at `off` cannot be written any more.
    pub fn set_unwritable(&self, off: u64) {
        self.inner.lock().unwrap().unwritable.insert(off / BLOCK);
    }

    pub fn set_drop_writes(&self, on: bool) {
        self.inner.lock().unwrap().drop_writes = on;
    }

    /// Block writes accepted so far.
    pub fn writes(&self) -> u64 {
        self.inner.lock().unwrap().writes
    }

    fn check(&self, off: u64, len: usize) -> Result<(), IoError> {
        let ok = off.is_multiple_of(BLOCK)
            && len.is_multiple_of(B)
            && off + len as u64 <= self.size;
        ok.then_some(()).ok_or(IoError)
    }

    fn tick(&self) -> Tick {
        self.fuse.as_ref().map_or(Tick::Run, |f| f.tick())
    }
}

impl Dev for MemDev {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.check(off, buf.len())?;
        if self.fuse.as_ref().is_some_and(|f| f.tripped()) {
            return Err(IoError);
        }
        let g = self.inner.lock().unwrap();
        for (i, out) in buf.chunks_mut(B).enumerate() {
            let n = off / BLOCK + i as u64;
            if g.unreadable.contains(&n) {
                return Err(IoError);
            }
            match g.view.get(&n) {
                Some(b) => out.copy_from_slice(b),
                None => out.fill(0),
            }
        }
        Ok(())
    }

    fn write(&self, off: u64, buf: &[u8]) -> Result<(), IoError> {
        self.check(off, buf.len())?;
        let mut g = self.inner.lock().unwrap();
        let blocks = buf.len() / B;
        if g.fail_writes || (0..blocks as u64).any(|i| g.unwritable.contains(&(off / BLOCK + i))) {
            return Err(IoError);
        }
        // A write cut by the power going reaches the cache in part.
        let take = match self.tick() {
            Tick::Run => blocks,
            Tick::Cut => g.writes as usize % (blocks + 1),
            Tick::Dead => return Err(IoError),
        };
        for (i, src) in buf.chunks(B).take(take).enumerate() {
            let n = off / BLOCK + i as u64;
            g.writes += 1;
            if g.drop_writes {
                continue;
            }
            g.unreadable.remove(&n);
            g.view.insert(n, src.into());
            if self.volatile {
                g.pending.push((n, src.into()));
            }
        }
        if take == blocks && !matches!(self.fuse.as_ref().map(|f| f.tripped()), Some(true)) {
            Ok(())
        } else {
            Err(IoError)
        }
    }

    fn flush(&self) -> Result<(), IoError> {
        match self.tick() {
            Tick::Run => {}
            Tick::Cut | Tick::Dead => return Err(IoError),
        }
        let mut g = self.inner.lock().unwrap();
        if g.fail_writes {
            return Err(IoError);
        }
        let pending = std::mem::take(&mut g.pending);
        for (n, data) in pending {
            g.durable.insert(n, data);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memdev_faults() {
        let d = MemDev::new(1 << 20);
        let mut buf = vec![7u8; 2 * B];
        d.write(4096, &buf).unwrap();
        d.corrupt(4096 + 5);
        d.read(4096, &mut buf).unwrap();
        assert_eq!(buf[5], 7 ^ 0xff);
        d.set_unreadable(8192);
        assert!(d.read(4096, &mut buf).is_err());
        d.write(8192, &buf[..B]).unwrap();
        assert!(d.read(4096, &mut buf).is_ok());
        assert!(d.read(1, &mut buf).is_err());
        assert!(d.read(1 << 20, &mut buf).is_err());
        d.set_drop_writes(true);
        d.write(0, &[9u8; B]).unwrap();
        let mut one = vec![1u8; B];
        d.read(0, &mut one).unwrap();
        assert_eq!(one, vec![0u8; B]);
    }

    #[test]
    fn a_power_cut_keeps_flushed_writes_and_some_of_the_rest() {
        let fuse = Fuse::new();
        let d = MemDev::volatile(1 << 20, fuse.clone());
        d.write(0, &[1u8; B]).unwrap();
        d.flush().unwrap();
        // 64 unflushed block writes: some survive, some do not.
        for n in 1..=64u64 {
            d.write(n * BLOCK, &[2u8; B]).unwrap();
        }
        d.crash(12345);
        let mut buf = vec![0u8; B];
        d.read(0, &mut buf).unwrap();
        assert_eq!(buf[0], 1);
        let kept = (1..=64u64)
            .filter(|n| {
                d.read(n * BLOCK, &mut buf).unwrap();
                buf[0] == 2
            })
            .count();
        assert!(kept > 8 && kept < 56, "kept {kept}");
    }

    #[test]
    fn the_fuse_cuts_the_nth_operation() {
        let fuse = Fuse::new();
        let d = MemDev::volatile(1 << 20, fuse.clone());
        fuse.arm(3);
        d.write(0, &[1u8; B]).unwrap();
        d.flush().unwrap();
        assert!(!fuse.tripped());
        assert!(d.write(0, &[2u8; 4 * B]).is_err());
        assert!(fuse.tripped());
        assert!(d.flush().is_err());
        assert!(d.read(0, &mut [0u8; B]).is_err());
        fuse.disarm();
        assert!(d.read(0, &mut [0u8; B]).is_ok());
    }
}
