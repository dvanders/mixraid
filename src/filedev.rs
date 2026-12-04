//! A drive that is a block device or, for tests, a regular file.
//!
//! On Linux the drive is opened with O_DIRECT where it can be, so that
//! what mixraid has written is on the drive, not in the page cache, and
//! a flush is the drive's own cache flush. Direct I/O wants its buffers
//! aligned in memory; the core's are not, so reads and writes go through
//! an aligned buffer here.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::Path;

use crate::dev::{Dev, IoError};
use crate::layout::BLOCK;

/// Alignment of direct I/O buffers: enough for any drive's sectors.
const ALIGN: usize = BLOCK as usize;

pub struct FileDev {
    file: File,
    size: u64,
    direct: bool,
}

/// Memory aligned for direct I/O.
struct Aligned {
    ptr: *mut u8,
    len: usize,
}

impl Aligned {
    fn new(len: usize) -> Aligned {
        let layout = Layout::from_size_align(len.max(ALIGN), ALIGN).expect("a sane buffer size");
        // SAFETY: the layout has a non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        Aligned { ptr, len: layout.size() }
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` is `len` bytes, allocated and initialised in
        // `new`, and owned by `self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr, Layout::from_size_align(self.len, ALIGN).unwrap()) }
    }
}

thread_local! {
    /// One buffer per thread, grown to the largest request seen.
    static BOUNCE: RefCell<Aligned> = RefCell::new(Aligned::new(1 << 20));
}

/// Runs `f` on an aligned buffer of at least `len` bytes.
fn bounce<R>(len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    BOUNCE.with(|b| {
        let mut b = b.borrow_mut();
        if b.len < len {
            *b = Aligned::new(len.next_multiple_of(ALIGN));
        }
        f(&mut b.bytes()[..len])
    })
}

fn aligned(off: u64, buf: &[u8]) -> bool {
    off.is_multiple_of(ALIGN as u64)
        && buf.len().is_multiple_of(ALIGN)
        && (buf.as_ptr() as usize).is_multiple_of(ALIGN)
}

#[cfg(target_os = "linux")]
fn options(write: bool, direct: bool, exclusive: bool) -> OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = OpenOptions::new();
    o.read(true).write(write);
    let mut flags = 0;
    if direct {
        flags |= libc::O_DIRECT;
    }
    if exclusive {
        // On a block device: nobody else has it open, mounted included.
        flags |= libc::O_EXCL;
    }
    o.custom_flags(flags);
    o
}

#[cfg(not(target_os = "linux"))]
fn options(write: bool, _direct: bool, _exclusive: bool) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.read(true).write(write);
    o
}

impl FileDev {
    /// Opens the drive for a pool to use, and locks it: a second mixraid
    /// working on the same pool would ruin it.
    pub fn open(path: &Path) -> std::io::Result<FileDev> {
        let dev = Self::open_as(path, true)?;
        // udev holds this lock for a moment while it looks at a block
        // device that has just appeared or been written to, so a busy
        // lock is given a little time before it is believed.
        for tries in 0.. {
            match dev.file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if tries < 30 => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(std::io::Error::other(
                        "in use by another mixraid (is the pool being served?)",
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(dev)
    }

    /// Opens the drive to look at only, whoever else has it open.
    pub fn open_read_only(path: &Path) -> std::io::Result<FileDev> {
        Self::open_as(path, false)
    }

    fn open_as(path: &Path, write: bool) -> std::io::Result<FileDev> {
        let kind = std::fs::metadata(path)?.file_type();
        let block = kind.is_block_device();
        if !block && !kind.is_file() {
            return Err(std::io::Error::other("neither a block device nor a regular file"));
        }
        // Buffered if asked for, or where direct I/O is not to be had.
        let want_direct = cfg!(target_os = "linux") && std::env::var_os("MIXRAID_BUFFERED").is_none();
        let exclusive = block && write;
        let (mut file, direct) = match options(write, want_direct, exclusive).open(path) {
            Ok(f) => (f, want_direct),
            Err(e) if want_direct && e.raw_os_error() == Some(22) => {
                (options(write, false, exclusive).open(path)?, false)
            }
            Err(e) => return Err(e),
        };
        // A block device's length is where its end is.
        let size = file.seek(SeekFrom::End(0))?;
        Ok(FileDev { file, size, direct })
    }

    /// Whether reads and writes bypass the page cache.
    pub fn is_direct(&self) -> bool {
        self.direct
    }
}

/// Whether the drive at `path` is one without seek times: a block
/// device the kernel calls non-rotational. `None` for a regular file
/// or where the kernel does not say.
pub fn is_fast(path: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.file_type().is_block_device() {
        return None;
    }
    let rdev = meta.rdev();
    // Linux's encoding of a device number.
    let major = ((rdev >> 32) & 0xffff_f000) | ((rdev >> 8) & 0xfff);
    let minor = ((rdev >> 12) & 0xffff_ff00) | (rdev & 0xff);
    let dev = format!("/sys/dev/block/{major}:{minor}");
    // A partition's queue is its disk's.
    let said = [format!("{dev}/queue/rotational"), format!("{dev}/../queue/rotational")]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    Some(said.trim() == "0")
}

impl Dev for FileDev {
    fn size(&self) -> u64 {
        self.size
    }

    fn parallel(&self) -> bool {
        true
    }

    fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), IoError> {
        if !self.direct || aligned(off, buf) {
            return self.file.read_exact_at(buf, off).map_err(|_| IoError);
        }
        bounce(buf.len(), |b| {
            self.file.read_exact_at(b, off).map_err(|_| IoError)?;
            buf.copy_from_slice(b);
            Ok(())
        })
    }

    fn write(&self, off: u64, buf: &[u8]) -> Result<(), IoError> {
        if !self.direct || aligned(off, buf) {
            return self.file.write_all_at(buf, off).map_err(|_| IoError);
        }
        bounce(buf.len(), |b| {
            b.copy_from_slice(buf);
            self.file.write_all_at(b, off).map_err(|_| IoError)
        })
    }

    fn flush(&self) -> Result<(), IoError> {
        self.file.sync_data().map_err(|_| IoError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_at_any_alignment_in_memory() {
        let path = std::env::temp_dir().join(format!("mixraid-filedev-{}", std::process::id()));
        std::fs::File::create(&path).unwrap().set_len(4 << 20).unwrap();
        let dev = FileDev::open(&path).unwrap();
        assert_eq!(dev.size(), 4 << 20);
        // A buffer that starts one byte into an allocation is not
        // aligned for direct I/O.
        let mut data = vec![0u8; 3 * ALIGN + 1];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        dev.write(8 * BLOCK, &data[1..]).unwrap();
        dev.flush().unwrap();
        let mut back = vec![0u8; 3 * ALIGN + 1];
        dev.read(8 * BLOCK, &mut back[1..]).unwrap();
        assert!(back[1..] == data[1..]);
        // A request larger than the buffer kept per thread.
        let mut big = vec![7u8; (2 << 20) + 1];
        dev.write(0, &big[1..]).unwrap();
        big.fill(0);
        dev.read(0, &mut big[1..]).unwrap();
        assert!(big[1..].iter().all(|&b| b == 7));
        // A second opener is refused while the first holds the lock.
        assert!(FileDev::open(&path).is_err());
        assert!(FileDev::open_read_only(&path).is_ok());
        drop(dev);
        assert!(FileDev::open(&path).is_ok());
        std::fs::remove_file(&path).unwrap();
    }
}
