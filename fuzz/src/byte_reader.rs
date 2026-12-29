//! Deterministic byte cursor helper with zero `arbitrary` overhead for raw file payloads.

pub struct ByteReader<'a> {
    data: &'a [u8],
}

impl<'a> ByteReader<'a> {
    #[inline]
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    /// Consumes a single leading byte (returning `0` if empty).
    #[inline]
    pub fn next_u8(&mut self) -> u8 {
        if let Some((&first, rest)) = self.data.split_first() {
            self.data = rest;
            first
        } else {
            0
        }
    }

    /// Selects a variant index in `0..count` from one leading byte.
    #[inline]
    pub fn select(&mut self, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        (self.next_u8() as usize) % count
    }

    /// Returns the remaining raw payload bytes.
    #[inline]
    pub fn remaining(&self) -> &'a [u8] {
        self.data
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}
