//! A drive that is a file: a regular file for tests, later a disk.
//!
//! Through the page cache for now, with `fdatasync` as the flush.
//! O_DIRECT, which a real drive wants, needs aligned buffers throughout
//! the core first.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::dev::{Dev, IoError};

pub struct FileDev {
    file: File,
    size: u64,
}

impl FileDev {
    /// Opens the file for a pool to use, and locks it: a second mixraid
    /// working on the same pool would ruin it.
    pub fn open(path: &Path) -> std::io::Result<FileDev> {
        let dev = Self::open_as(path, true)?;
        dev.file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => {
                std::io::Error::other("in use by another mixraid (is the pool being served?)")
            }
            std::fs::TryLockError::Error(e) => e,
        })?;
        Ok(dev)
    }

    /// Opens the file to look at only, whoever else has it open.
    pub fn open_read_only(path: &Path) -> std::io::Result<FileDev> {
        Self::open_as(path, false)
    }

    fn open_as(path: &Path, write: bool) -> std::io::Result<FileDev> {
        let file = OpenOptions::new().read(true).write(write).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::other("only regular files are supported so far"));
        }
        Ok(FileDev { size: meta.len(), file })
    }
}

impl Dev for FileDev {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.file.read_exact_at(buf, off).map_err(|_| IoError)
    }

    fn write(&self, off: u64, buf: &[u8]) -> Result<(), IoError> {
        self.file.write_all_at(buf, off).map_err(|_| IoError)
    }

    fn flush(&self) -> Result<(), IoError> {
        self.file.sync_data().map_err(|_| IoError)
    }
}
