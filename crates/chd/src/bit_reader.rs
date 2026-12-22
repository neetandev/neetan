//! Reader of big endian bit fields.

/// Largest number of bits of one read.
pub(crate) const MAXIMUM_FIELD_BITS: u32 = 32;

/// Reader of bit fields from a byte slice. The highest bit of each byte comes first.
pub(crate) struct BitReader<'a> {
    /// The input.
    input: &'a [u8],
    /// Number of bits that were read.
    position: usize,
}

impl<'a> BitReader<'a> {
    /// Creates a reader at the start of a slice.
    pub(crate) fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    /// Returns the next bits without a step forward. Zero bits follow the end of the input.
    pub(crate) fn peek(&self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let rest = &self.input[(self.position / 8).min(self.input.len())..];
        let mut window = [0; 8];
        let length = rest.len().min(window.len());
        window[..length].copy_from_slice(&rest[..length]);
        ((u64::from_be_bytes(window) << (self.position % 8)) >> (u64::BITS - count)) as u32
    }

    /// Goes forward. Returns `None` when the input has fewer bits.
    pub(crate) fn skip(&mut self, count: u32) -> Option<()> {
        let position = self.position + count as usize;
        if position > self.input.len() * 8 {
            return None;
        }
        self.position = position;
        Some(())
    }

    /// Reads a field of at most [`MAXIMUM_FIELD_BITS`] bits.
    pub(crate) fn read(&mut self, count: u32) -> Option<u32> {
        let value = self.peek(count);
        self.skip(count)?;
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies fields of all sizes at all positions of a byte.
    #[test]
    fn fields_at_all_positions() {
        let input: Vec<u8> = (0..24u32).map(|index| (index * 73 + 41) as u8).collect();
        let bits: Vec<u32> = input
            .iter()
            .flat_map(|&byte| (0..8).map(move |bit| u32::from(byte >> (7 - bit)) & 1))
            .collect();
        for start in 0..16 {
            for count in 0..=MAXIMUM_FIELD_BITS {
                let mut reader = BitReader::new(&input);
                reader.skip(start as u32).unwrap();
                let expected = bits[start..start + count as usize]
                    .iter()
                    .fold(0, |value, bit| (value << 1) | bit);
                assert_eq!(reader.read(count), Some(expected), "{count} at {start}");
            }
        }
    }

    /// Verifies the zero bits and the error at the end of the input.
    #[test]
    fn the_end_of_the_input() {
        let mut reader = BitReader::new(&[0xFF, 0xFF]);
        assert_eq!(reader.read(10), Some(0x3FF));
        assert_eq!(reader.peek(8), 0xFC);
        assert_eq!(reader.read(8), None);
        assert_eq!(reader.read(6), Some(0x3F));
        assert_eq!(reader.peek(32), 0);
        assert_eq!(reader.read(0), Some(0));
        assert_eq!(reader.read(1), None);
    }
}
