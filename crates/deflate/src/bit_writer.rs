//! Bit buffer in front of a byte slice, with the least significant bit first.

/// Writes bits into a byte slice. The slice must hold all bits that are written.
pub(crate) struct BitWriter<'a> {
    /// The whole output.
    output: &'a mut [u8],
    /// Offset of the next output byte.
    position: usize,
    /// Bits that wait for the output, the next one in bit 0.
    buffer: u64,
    /// Number of bits in `buffer`, below 32 between two calls.
    count: u32,
}

impl<'a> BitWriter<'a> {
    /// Creates a writer at the start of `output`.
    pub(crate) fn new(output: &'a mut [u8]) -> Self {
        Self {
            output,
            position: 0,
            buffer: 0,
            count: 0,
        }
    }

    /// Returns the number of bits written so far.
    pub(crate) fn bit_position(&self) -> u64 {
        self.position as u64 * 8 + u64::from(self.count)
    }

    /// Writes the low `count` bits of `value`, at most 32. The bits above are zero.
    #[inline(always)]
    pub(crate) fn write(&mut self, value: u32, count: u32) {
        self.buffer |= u64::from(value) << self.count;
        self.count += count;
        if self.count >= 32 {
            self.output[self.position..self.position + 4]
                .copy_from_slice(&(self.buffer as u32).to_le_bytes());
            self.position += 4;
            self.buffer >>= 32;
            self.count -= 32;
        }
    }

    /// Fills the present byte with zero bits and empties the buffer.
    pub(crate) fn align_to_byte(&mut self) {
        while self.count > 0 {
            self.output[self.position] = self.buffer as u8;
            self.position += 1;
            self.buffer >>= 8;
            self.count = self.count.saturating_sub(8);
        }
    }

    /// Writes whole bytes at a byte boundary.
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        self.align_to_byte();
        self.output[self.position..self.position + bytes.len()].copy_from_slice(bytes);
        self.position += bytes.len();
    }

    /// Fills the last byte with zero bits and returns the number of bytes.
    pub(crate) fn finish(mut self) -> usize {
        self.align_to_byte();
        self.position
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bit_reader::BitReader, test_data::Random};

    #[test]
    fn reader_returns_the_written_bits() {
        let mut random = Random::new(8);
        for total in 0..200 {
            let values: Vec<(u32, u32)> = (0..total)
                .map(|_| {
                    let count = random.below(17) as u32;
                    (random.below(1 << count) as u32, count)
                })
                .collect();
            let bits: u32 = values.iter().map(|&(_, count)| count).sum();
            let mut output = vec![0xFF; bits.div_ceil(8) as usize];
            let mut writer = BitWriter::new(&mut output);
            for &(value, count) in &values {
                writer.write(value, count);
            }
            assert_eq!(writer.bit_position(), u64::from(bits));
            assert_eq!(writer.finish(), bits.div_ceil(8) as usize);
            let mut reader = BitReader::new(&output);
            for &(value, count) in &values {
                assert_eq!(reader.read(count), Ok(value));
            }
        }
    }

    #[test]
    fn bytes_start_at_a_byte_boundary() {
        for count in 0..=32 {
            let mut output = [0xFF; 8];
            let mut writer = BitWriter::new(&mut output);
            writer.write(0, count);
            writer.write_bytes(&[1, 2, 3]);
            writer.write(1, 1);
            let length = count.div_ceil(8) as usize;
            assert_eq!(writer.finish(), length + 4);
            assert_eq!(output[..length], [0; 4][..length]);
            assert_eq!(output[length..length + 4], [1, 2, 3, 1]);
        }
    }
}
