//! Fixed sizes of the on-disk layout.

/// A drive is cut into slabs of this size.
pub const SLAB: u64 = 1 << 30;
/// Checksums cover blocks of this size.
pub const BLOCK: u64 = 4096;
/// One drive's share of a stripe.
pub const STRIPE_UNIT: u64 = 64 << 10;
/// Kept at the start of every drive for the superblock and the two pool
/// map areas, and at the end for the second superblock.
pub const RESERVED_HEAD: u64 = 64 << 20;
pub const RESERVED_TAIL: u64 = 1 << 20;
/// Bytes of one checksum (CRC32C).
pub const CSUM: u64 = 4;
/// Each slab stores its own checksums and those of the next two members
/// of its chunk, so a rebuilt block can be verified with two drives gone.
pub const CSUM_COPIES: u64 = 3;

/// The head of every slab: block 0 will say which chunk the slab belongs
/// to, block 1 is the chunk's written-stripe bitmap. The rest is spare.
pub const SLAB_HEADER: u64 = 64 << 10;

/// Room for one copy of a slab's checksums, block-aligned.
pub const CSUM_AREA: u64 = 1 << 20;
/// The checksum region after the slab header: `CSUM_COPIES` areas.
pub const CSUM_REGION: u64 = CSUM_AREA * CSUM_COPIES;

/// Stripe units of payload in one slab: what is left of the slab after
/// its header and checksum region.
pub const fn units_per_slab() -> u64 {
    (SLAB - SLAB_HEADER - CSUM_REGION) / STRIPE_UNIT
}

/// Payload bytes in one slab.
pub const fn slab_payload() -> u64 {
    units_per_slab() * STRIPE_UNIT
}

/// Whole slabs a drive of `bytes` provides.
pub const fn slabs_on(bytes: u64) -> u64 {
    bytes.saturating_sub(RESERVED_HEAD + RESERVED_TAIL) / SLAB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_region_fits() {
        let blocks = slab_payload() / BLOCK;
        assert!(blocks * CSUM <= CSUM_AREA);
        assert!(SLAB_HEADER + CSUM_REGION + slab_payload() <= SLAB);
        // one bit per stripe fits the bitmap block, with its checksum
        assert!(units_per_slab().div_ceil(64) * 8 <= BLOCK - 4);
        assert_eq!(CSUM_AREA % BLOCK, 0);
        // and it costs well under 1%
        assert!(SLAB - slab_payload() < SLAB / 100);
    }
}
