//! CRC32C (Castagnoli): the CPU's instruction where there is one, a
//! table otherwise. The values are the same.

const fn table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static TABLE: [u32; 256] = table();

fn by_table(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c = TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn by_cpu(data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let mut c = !0u32 as u64;
    let (words, rest) = data.as_chunks::<8>();
    for w in words {
        c = _mm_crc32_u64(c, u64::from_le_bytes(*w));
    }
    let mut c = c as u32;
    for &b in rest {
        c = _mm_crc32_u8(c, b);
    }
    !c
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn by_cpu(data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let mut c = !0u32;
    let (words, rest) = data.as_chunks::<8>();
    for w in words {
        c = __crc32cd(c, u64::from_le_bytes(*w));
    }
    for &b in rest {
        c = __crc32cb(c, b);
    }
    !c
}

pub fn crc32c(data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU has the instruction.
        return unsafe { by_cpu(data) };
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU has the instruction.
        return unsafe { by_cpu(data) };
    }
    by_table(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        // The check value from the CRC catalogue, and RFC 3720's zeros.
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(by_table(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn the_cpu_and_the_table_agree() {
        let mut rng = crate::testutil::Rng::new(11);
        for len in (0..70).chain([4096, 65536, 65537]) {
            let mut data = vec![0u8; len];
            rng.fill(&mut data);
            assert_eq!(crc32c(&data), by_table(&data), "{len} bytes");
        }
    }
}
