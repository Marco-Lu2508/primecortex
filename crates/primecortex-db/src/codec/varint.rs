//! Unsigned LEB128 varints.

use crate::error::{Error, Result};

/// Append `value` as an unsigned LEB128 varint to `out`.
pub fn encode_u64(value: u64, out: &mut Vec<u8>) {
    let mut value = value;
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Number of bytes `value` occupies as an unsigned LEB128 varint.
#[must_use]
pub const fn encoded_len(value: u64) -> usize {
    let mut len = 1usize;
    let mut value = value;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

/// Decode one unsigned LEB128 varint from `data` at `*pos`, advancing `pos`.
/// Rejects encodings longer than 10 bytes or overflowing `u64`, and
/// non-canonical trailing-zero padding is accepted (decoders are lenient,
/// encoders always emit the canonical shortest form).
pub fn decode_u64(data: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    loop {
        let Some(&byte) = data.get(*pos) else {
            return Err(Error::Codec("varint past end of input".into()));
        };
        *pos += 1;
        if shift == 63 && byte > 1 {
            return Err(Error::Codec("varint overflow".into()));
        }
        result |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift > 63 {
            return Err(Error::Codec("varint too long".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_u64, encode_u64, encoded_len};

    fn round_trip(value: u64) {
        let mut out = Vec::new();
        encode_u64(value, &mut out);
        assert_eq!(out.len(), encoded_len(value));
        let mut pos = 0usize;
        assert_eq!(decode_u64(&out, &mut pos).unwrap(), value);
        assert_eq!(pos, out.len());
    }

    #[test]
    fn boundaries() {
        for value in [
            0u64,
            1,
            127,
            128,
            255,
            300,
            16_384,
            u32::MAX as u64,
            u64::from(u32::MAX) + 1,
            u64::MAX - 1,
            u64::MAX,
        ] {
            round_trip(value);
        }
    }

    #[test]
    fn random_round_trip() {
        let mut state: u64 = 0x243F_6A88_85A3_08D3;
        for _ in 0..10_000 {
            // xorshift64*
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let value = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            round_trip(value);
        }
    }

    #[test]
    fn rejects_truncated_and_overflowing() {
        let mut pos = 0usize;
        assert!(decode_u64(&[0x80], &mut pos).is_err());
        let mut pos = 0usize;
        assert!(decode_u64(&[], &mut pos).is_err());
        let mut pos = 0usize;
        // 10 continuation bytes then payload: exceeds u64 varint form.
        assert!(decode_u64(&[0xFF; 11], &mut pos).is_err());
    }

    #[test]
    fn sequential_values() {
        let mut out = Vec::new();
        encode_u64(1, &mut out);
        encode_u64(300, &mut out);
        let mut pos = 0usize;
        assert_eq!(decode_u64(&out, &mut pos).unwrap(), 1);
        assert_eq!(decode_u64(&out, &mut pos).unwrap(), 300);
        assert_eq!(pos, out.len());
    }
}
