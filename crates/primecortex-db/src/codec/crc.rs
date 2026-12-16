//! CRC-32C (Castagnoli) checksum: hand-written slicing-by-8, no
//! dependencies. Reflected polynomial `0x82F63B78`, init/xorout
//! `0xFFFF_FFFF`. Test vectors are the standard RFC 3720 check values.

/// Reflected Castagnoli polynomial.
const POLY: u32 = 0x82F6_3B78;

const fn build_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut k = 1usize;
    while k < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = tables[k - 1][i];
            tables[k][i] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
}

const TABLES: [[u32; 256]; 8] = build_tables();

/// Whether the x86_64 SSE4.2 CRC32 instruction (which computes
/// CRC-32C directly) is available, detected once per process.
/// Measured on the bench host: ~10 GB/s vs ~2 GB/s for
/// slicing-by-8, which made CRC the largest CPU cost of 20 KB
/// frames (~11 us per frame) and ~12% of the 1M-put bulk frame.
fn hw_crc_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| std::is_x86_feature_detected!("sse4.2"))
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Feed `data` into CRC state `crc` with the SSE4.2 CRC32
/// instruction. The instruction's polynomial is CRC-32C
/// (Castagnoli, reflected), matching the table implementation.
#[cfg(target_arch = "x86_64")]
fn update_hw(crc: &mut u32, data: &[u8]) {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let mut state = u64::from(*crc);
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().unwrap_or_default());
        // SAFETY: `update` only reaches here after
        // `hw_crc_available()` detected SSE4.2 at runtime; the
        // intrinsics used are exactly the SSE4.2 CRC32 pair.
        state = unsafe { _mm_crc32_u64(state, word) };
    }
    for &byte in chunks.remainder() {
        // SAFETY: same runtime SSE4.2 detection as above.
        state = u64::from(unsafe { _mm_crc32_u8(state as u32, byte) });
    }
    *crc = state as u32;
}

/// Feed `data` into CRC state `crc` with slicing-by-8 tables.
fn update_slicing(crc: &mut u32, data: &[u8]) {
    let mut state = *crc;
    for chunk in data.chunks(8) {
        if chunk.len() < 8 {
            for &byte in chunk {
                state = TABLES[0][((state ^ u32::from(byte)) & 0xFF) as usize] ^ (state >> 8);
            }
            break;
        }
        let lo = u32::from_le_bytes(chunk[0..4].try_into().unwrap_or_default()) ^ state;
        let hi = u32::from_le_bytes(chunk[4..8].try_into().unwrap_or_default());
        state = TABLES[7][(lo & 0xFF) as usize]
            ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ TABLES[4][((lo >> 24) & 0xFF) as usize]
            ^ TABLES[3][(hi & 0xFF) as usize]
            ^ TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ TABLES[0][((hi >> 24) & 0xFF) as usize];
    }
    *crc = state;
}

/// Incremental CRC-32C hasher (hardware CRC32C where available,
/// slicing-by-8 otherwise).
#[derive(Debug, Clone, Copy)]
pub struct Crc32c(u32);

impl Crc32c {
    /// Start a new checksum (init state).
    #[must_use]
    pub const fn new() -> Self {
        Self(0xFFFF_FFFF)
    }

    /// Feed more bytes.
    pub fn update(&mut self, data: &[u8]) {
        #[cfg(target_arch = "x86_64")]
        if hw_crc_available() {
            update_hw(&mut self.0, data);
            return;
        }
        update_slicing(&mut self.0, data);
    }

    /// Final checksum value.
    #[must_use]
    pub const fn finish(self) -> u32 {
        self.0 ^ 0xFFFF_FFFF
    }
}

impl Default for Crc32c {
    fn default() -> Self {
        Self::new()
    }
}

/// CRC-32C of `data` in one call.
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    let mut hasher = Crc32c::new();
    hasher.update(data);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::crc32c;

    #[test]
    fn standard_vectors() {
        // Standard CRC-32C check values (reflected convention; the
        // "123456789" check value 0xE3069283 is the catalogue value).
        assert_eq!(crc32c(b""), 0x0000_0000);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
        let ascending: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c(&ascending), 0x46DD_794E);
        let descending: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c(&descending), 0x113F_DB5C);
    }

    #[test]
    fn hw_path_matches_slicing_when_available() {
        // The dispatched path (hardware where detected) must agree
        // with the slicing-by-8 reference on every length class,
        // including remainders and the bench frame sizes.
        let mut seed = 0x1234_5678u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut lens: Vec<usize> = (0..130).collect();
        lens.extend([255, 256, 257, 2048, 20_480, 65_535]);
        for len in lens {
            let data: Vec<u8> = (0..len).map(|_| (next() >> 32) as u8).collect();
            let mut reference = 0xFFFF_FFFFu32;
            super::update_slicing(&mut reference, &data);
            let expected = reference ^ 0xFFFF_FFFF;
            assert_eq!(crc32c(&data), expected, "len {len}");
        }
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut hasher = super::Crc32c::new();
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finish(), crc32c(&data));
        // Odd chunk boundaries around the 8-byte stride.
        for split in [1usize, 7, 8, 9, 15, 16, 17] {
            let mut h = super::Crc32c::new();
            h.update(&data[..split]);
            h.update(&data[split..]);
            assert_eq!(h.finish(), crc32c(&data), "split at {split}");
        }
    }
}
