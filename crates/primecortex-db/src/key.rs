//! Order-preserving composite keys.
//!
//! A [`Key`] builder appends typed fields so that byte order equals tuple
//! order: strings/byte strings are escaped (`0x00` → `0x00 0xFF`, field
//! terminator `0x00 0x00`), unsigned integers are big-endian, signed
//! integers flip the sign bit, and floats use the total-order transform.
//! This lets one `BTreeMap<Vec<u8>, _>` serve prefix scans, range scans
//! and composite ordering with plain byte comparison.

use crate::error::{Error, Result};

/// Builder for order-preserving composite keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Key(Vec<u8>);

impl Key {
    /// Start an empty key.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Wrap existing encoded bytes (e.g. read back from storage).
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Borrow the encoded bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Consume the builder, returning the encoded bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    fn push_escaped(&mut self, raw: &[u8]) {
        for &byte in raw {
            if byte == 0x00 {
                self.0.push(0x00);
                self.0.push(0xFF);
            } else {
                self.0.push(byte);
            }
        }
        self.0.push(0x00);
        self.0.push(0x00);
    }

    /// Append a string field (order-preserving, terminator included).
    #[must_use]
    pub fn str(mut self, value: &str) -> Self {
        self.push_escaped(value.as_bytes());
        self
    }

    /// Append a raw byte-string field (order-preserving escaped).
    #[must_use]
    pub fn bytes(mut self, value: &[u8]) -> Self {
        self.push_escaped(value);
        self
    }

    /// Append a `u8` field.
    #[must_use]
    pub fn u8(mut self, value: u8) -> Self {
        self.0.push(value);
        self
    }

    /// Append a `u32` field (big-endian).
    #[must_use]
    pub fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// Append a `u64` field (big-endian).
    #[must_use]
    pub fn u64(mut self, value: u64) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// Append an `i64` field (sign-bit flipped, big-endian).
    #[must_use]
    pub fn i64(mut self, value: i64) -> Self {
        let flipped = (value as u64) ^ (1u64 << 63);
        self.0.extend_from_slice(&flipped.to_be_bytes());
        self
    }

    /// Append an `f64` field using the total-order transform
    /// (negative floats flip all bits, positive floats flip the sign bit),
    /// so byte order matches numeric order, with `-0.0 < 0.0`.
    #[must_use]
    pub fn f64(mut self, value: f64) -> Self {
        let bits = value.to_bits();
        let ordered = if bits & (1u64 << 63) != 0 {
            !bits
        } else {
            bits | (1u64 << 63)
        };
        self.0.extend_from_slice(&ordered.to_be_bytes());
        self
    }

    /// Append a `bool` field (false = 0, true = 1).
    #[must_use]
    pub fn bool(mut self, value: bool) -> Self {
        self.0.push(u8::from(value));
        self
    }
}

/// Cursor for decoding fields appended by [`Key`] in the same order.
#[derive(Debug, Clone)]
pub struct KeyReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> KeyReader<'a> {
    /// Start reading from encoded key bytes.
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// True when every byte has been consumed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.data.len())
            .ok_or_else(|| Error::Codec("key field past end".into()))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// Read an escaped byte-string field.
    pub fn bytes(&mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let Some(&byte) = self.data.get(self.pos) else {
                return Err(Error::Codec("unterminated key string".into()));
            };
            self.pos += 1;
            if byte == 0x00 {
                match self.data.get(self.pos) {
                    Some(0xFF) => {
                        self.pos += 1;
                        out.push(0x00);
                    }
                    Some(0x00) => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    _ => return Err(Error::Codec("bad escape in key string".into())),
                }
            } else {
                out.push(byte);
            }
        }
    }

    /// Read a string field.
    pub fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| Error::Codec("key string not utf8".into()))
    }

    /// Read a `u8` field.
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// Read a `u32` field.
    pub fn u32(&mut self) -> Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes(bytes.try_into().unwrap_or_default()))
    }

    /// Read a `u64` field.
    pub fn u64(&mut self) -> Result<u64> {
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes(bytes.try_into().unwrap_or_default()))
    }

    /// Read an `i64` field.
    pub fn i64(&mut self) -> Result<i64> {
        let raw = self.u64()?;
        Ok((raw ^ (1u64 << 63)) as i64)
    }

    /// Read an `f64` field.
    pub fn f64(&mut self) -> Result<f64> {
        let ordered = self.u64()?;
        let bits = if ordered & (1u64 << 63) != 0 {
            ordered ^ (1u64 << 63)
        } else {
            !ordered
        };
        Ok(f64::from_bits(bits))
    }

    /// Read a `bool` field.
    pub fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(Error::Codec(format!("invalid bool byte {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Key, KeyReader};

    #[test]
    fn field_round_trip() {
        let key = Key::new()
            .str("schön")
            .u64(u64::MAX)
            .i64(-42)
            .f64(-1.5)
            .bool(true)
            .bytes(b"a\0b\0")
            .u8(255)
            .u32(7)
            .f64(0.0)
            .str("");
        let mut reader = KeyReader::new(key.as_bytes());
        assert_eq!(reader.str().unwrap(), "schön");
        assert_eq!(reader.u64().unwrap(), u64::MAX);
        assert_eq!(reader.i64().unwrap(), -42);
        assert_eq!(reader.f64().unwrap(), -1.5);
        assert!(reader.bool().unwrap());
        assert_eq!(reader.bytes().unwrap(), b"a\0b\0");
        assert_eq!(reader.u8().unwrap(), 255);
        assert_eq!(reader.u32().unwrap(), 7);
        assert_eq!(reader.f64().unwrap(), 0.0);
        assert_eq!(reader.str().unwrap(), "");
        assert!(reader.is_empty());
    }

    #[test]
    fn string_order_is_byte_order() {
        let words = ["", "a", "a\0x", "aa", "ab", "b", "schon", "schön", "z"];
        let keys: Vec<Vec<u8>> = words
            .iter()
            .map(|w| Key::new().str(w).into_bytes())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn numeric_order_is_byte_order() {
        let ints: Vec<i64> = vec![i64::MIN, -1, 0, 1, i64::MAX];
        let keys: Vec<Vec<u8>> = ints
            .iter()
            .map(|v| Key::new().i64(*v).into_bytes())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        let floats = [-2.5f64, -0.0, 0.0, 0.5, 3.25, 1e300];
        let fkeys: Vec<Vec<u8>> = floats
            .iter()
            .map(|v| Key::new().f64(*v).into_bytes())
            .collect();
        let mut fsorted = fkeys.clone();
        fsorted.sort();
        assert_eq!(fkeys, fsorted);
    }

    #[test]
    fn tuple_order_property() {
        // Seeded xorshift: random (word, number) tuples must sort the same
        // encoded as tuples.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let alphabet = b"ab\0z\xff";
        let mut tuples: Vec<(String, u64, i64)> = Vec::new();
        for _ in 0..2000 {
            let len = (next() % 5) as usize;
            let word: String = (0..len)
                .map(|_| alphabet[(next() as usize) % alphabet.len()] as char)
                .collect();
            tuples.push((word, next(), (next() as i64).wrapping_abs()));
        }
        let mut by_tuple = tuples.clone();
        by_tuple.sort();
        let mut by_bytes: Vec<(String, u64, i64)> = tuples.clone();
        by_bytes.sort_by_key(|(word, n, neg)| Key::new().str(word).u64(*n).i64(*neg).into_bytes());
        assert_eq!(by_tuple, by_bytes);
    }

    #[test]
    fn prefix_property() {
        let base = Key::new().str("session").u64(42);
        let full = Key::new().str("session").u64(42).str("msg").u64(7);
        assert!(full.as_bytes().starts_with(base.as_bytes()));
        let other = Key::new().str("session").u64(43);
        assert!(!other.as_bytes().starts_with(base.as_bytes()));
    }
}
