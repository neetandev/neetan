//! Bit buffer over a byte slice, with the least significant bit first.

use crate::DecodeError;

/// Number of bytes that a fast refill reads.
pub(crate) const REFILL_BYTES: usize = 8;

/// Smallest number of valid bits after a refill away from the end of the input.
pub(crate) const REFILLED_BITS: u32 = 56;

/// Reads bits from a byte slice.
///
/// Bits of `buffer` at or above `count` are either zero or equal to the input that follows.
pub(crate) struct BitReader<'a> {
    /// The whole input.
    pub(crate) input: &'a [u8],
    /// Offset of the next input byte that `count` does not cover.
    pub(crate) position: usize,
    /// Bits that wait for their use, the next one in bit 0.
    pub(crate) buffer: u64,
    /// Number of valid bits in `buffer`.
    pub(crate) count: u32,
}

impl<'a> BitReader<'a> {
    /// Creates a reader at the start of `input`.
    pub(crate) fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            position: 0,
            buffer: 0,
            count: 0,
        }
    }

    /// Fills the buffer to at least 56 bits, or with all the bits left in the input.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        if let Some(bytes) = self.input[self.position..].first_chunk::<REFILL_BYTES>() {
            self.buffer |= u64::from_le_bytes(*bytes) << self.count;
            self.position += ((63 - self.count) >> 3) as usize;
            self.count |= REFILLED_BITS;
        } else {
            self.refill_near_end();
        }
    }

    /// Fills the buffer byte by byte.
    #[cold]
    fn refill_near_end(&mut self) {
        while self.count < REFILLED_BITS
            && let Some(&byte) = self.input.get(self.position)
        {
            self.buffer |= u64::from(byte) << self.count;
            self.position += 1;
            self.count += 8;
        }
    }

    /// Removes `count` bits from the buffer. Fails when the buffer holds fewer bits.
    #[inline(always)]
    pub(crate) fn consume(&mut self, count: u32) -> Result<(), DecodeError> {
        if count > self.count {
            return Err(DecodeError::TruncatedInput);
        }
        self.buffer >>= count;
        self.count -= count;
        Ok(())
    }

    /// Reads `count` bits, at most 16.
    #[inline(always)]
    pub(crate) fn read(&mut self, count: u32) -> Result<u32, DecodeError> {
        if self.count < count {
            self.refill();
        }
        let value = self.buffer as u32 & ((1 << count) - 1);
        self.consume(count)?;
        Ok(value)
    }

    /// Drops the bits up to the next byte boundary and empties the buffer.
    pub(crate) fn align_to_byte(&mut self) {
        self.position = self.consumed_bytes();
        self.buffer = 0;
        self.count = 0;
    }

    /// Returns the number of input bytes used so far. A partly used byte counts as used.
    pub(crate) fn consumed_bytes(&self) -> usize {
        self.position - (self.count >> 3) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_bit_in_order() {
        let input: Vec<u8> = (0..40u32).map(|index| (index * 89 + 3) as u8).collect();
        for width in 1..=16u32 {
            let mut reader = BitReader::new(&input);
            let mut bit = 0usize;
            while bit + width as usize <= input.len() * 8 {
                let expected = (0..width as usize).fold(0, |value, index| {
                    let source = bit + index;
                    value | u32::from(input[source / 8] >> (source % 8) & 1) << index
                });
                assert_eq!(reader.read(width), Ok(expected), "width {width}, bit {bit}");
                bit += width as usize;
                assert_eq!(reader.consumed_bytes(), bit.div_ceil(8));
            }
            let left = input.len() as u32 * 8 - bit as u32;
            assert_eq!(reader.read(left + 1), Err(DecodeError::TruncatedInput));
        }
    }

    #[test]
    fn alignment_returns_the_bytes_read_ahead() {
        let input = [0xFFu8; 20];
        for used in 0..=16 {
            let mut reader = BitReader::new(&input);
            reader.refill();
            reader.consume(used).unwrap();
            reader.align_to_byte();
            assert_eq!(reader.position, used.div_ceil(8) as usize);
            assert_eq!((reader.buffer, reader.count), (0, 0));
        }
    }
}
