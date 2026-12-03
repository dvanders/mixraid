//! mixraid: a checksummed double-parity array for mixed-size drives.
//!
//! The design is in `docs/design/index.html`. This crate is the core as
//! plain logic, with no I/O of its own, so that it can be driven by a
//! simulator before it is driven by ublk.

