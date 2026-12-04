//! mixraid: a checksummed double-parity array for mixed-size drives.
//!
//! The design is in `docs/design/index.html`. This crate is the core as
//! plain logic, with no I/O of its own, so that it can be driven by a
//! simulator before it is driven by ublk.

pub mod alloc;
pub mod array;
pub mod crc;
pub mod ctl;
pub mod dev;
pub mod filedev;
pub mod geom;
pub mod layout;
pub mod log;
pub mod meta;
pub mod parity;
#[cfg(target_os = "linux")]
pub mod serve;
pub mod size;
#[cfg(test)]
mod crashtest;
#[cfg(test)]
mod testutil;
