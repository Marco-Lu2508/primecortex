//! Seeded SplitMix64 PRNG (no `rand` dependency): deterministic
//! sequences for random point gets, kill timings and fuzz cases.

use std::ops::Range;

/// SplitMix64 generator. Same seed ⇒ same sequence, everywhere.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Create a generator from an explicit seed.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64-bit value (SplitMix64 finalizer over the stepped state).
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Next value reduced modulo `bound` (`bound` must be non-zero).
    /// Modulo bias is irrelevant for bench/torture sampling.
    pub fn below(&mut self, bound: u64) -> u64 {
        debug_assert!(bound > 0, "bound must be non-zero");
        if bound == 0 {
            return 0;
        }
        self.next_u64() % bound
    }

    /// Next value in `range` (half-open).
    pub fn range_u64(&mut self, range: Range<u64>) -> u64 {
        range.start + self.below(range.end - range.start)
    }

    /// Next value in `range` (half-open), `usize` flavour.
    pub fn range_usize(&mut self, range: Range<usize>) -> usize {
        range.start + (self.below((range.end - range.start) as u64) as usize)
    }

    /// Fill `out` with pseudorandom bytes from the stream.
    pub fn fill_bytes(&mut self, out: &mut [u8]) {
        let (chunks, remainder) = out.as_chunks_mut::<8>();
        for chunk in chunks {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        if !remainder.is_empty() {
            let bytes = self.next_u64().to_le_bytes();
            remainder.copy_from_slice(&bytes[..remainder.len()]);
        }
    }
}

/// Derive an independent child seed from a base seed and a case index.
#[must_use]
pub fn derive_seed(base: u64, case: u64) -> u64 {
    let mut rng = SplitMix64::new(base ^ 0xA076_1D64_78BD_642F);
    let _ = rng.next_u64();
    rng.next_u64() ^ case.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vector_seed_zero() {
        // SplitMix64 reference outputs for seed 0 (first three values).
        let mut rng = SplitMix64::new(0);
        assert_eq!(rng.next_u64(), 0xE220_A839_7B1D_CDAF);
        assert_eq!(rng.next_u64(), 0x6E78_9E6A_A1B9_65F4);
        assert_eq!(rng.next_u64(), 0x06C4_5D18_8009_454F);
    }

    #[test]
    fn deterministic_and_range_bounded() {
        let mut a = SplitMix64::new(42);
        let mut b = SplitMix64::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let mut rng = SplitMix64::new(7);
        for _ in 0..1_000 {
            assert!(rng.below(10) < 10);
            assert!((5..15).contains(&rng.range_u64(5..15)));
            assert!((2..9).contains(&rng.range_usize(2..9)));
        }
    }

    #[test]
    fn fill_bytes_deterministic_and_sized() {
        let mut a = SplitMix64::new(99);
        let mut b = SplitMix64::new(99);
        let mut buf_a = vec![0u8; 37];
        let mut buf_b = vec![0u8; 37];
        a.fill_bytes(&mut buf_a);
        b.fill_bytes(&mut buf_b);
        assert_eq!(buf_a, buf_b);
        assert!(buf_a.iter().any(|&x| x != 0));
        let mut other = SplitMix64::new(100);
        let mut buf_c = vec![0u8; 37];
        other.fill_bytes(&mut buf_c);
        assert_ne!(buf_a, buf_c);
    }

    #[test]
    fn derive_seed_stable_and_distinct() {
        assert_eq!(derive_seed(123, 4), derive_seed(123, 4));
        assert_ne!(derive_seed(123, 4), derive_seed(123, 5));
        assert_ne!(derive_seed(123, 4), derive_seed(124, 4));
    }
}
