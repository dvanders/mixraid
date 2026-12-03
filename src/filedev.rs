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
    pub fn open(path: &Path) -> std::io::Result<FileDev> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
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
