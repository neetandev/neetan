//! Writer of big endian bit fields.

/// Writer of bit fields into bytes. The highest bit of each byte comes first.
#[derive(Default)]
pub(crate) struct BitWriter {
    /// The complete bytes.
    bytes: Vec<u8>,
    /// The bits after the last complete byte, in the lowest places.
    pending: u64,
    /// Number of bits after the last complete byte.
    pending_count: u32,
}

impl BitWriter {
    /// Appends the lowest bits of a value. The field has at most 32 bits.
    pub(crate) fn write(&mut self, value: u32, count: u32) {
        let field = u64::from(value) & ((1 << count) - 1);
        self.pending = (self.pending << count) | field;
        self.pending_count += count;
        while self.pending_count >= u8::BITS {
            self.pending_count -= u8::BITS;
            self.bytes.push((self.pending >> self.pending_count) as u8);
        }
    }

    /// Returns the bytes with zero bits at the end.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        if self.pending_count > 0 {
            self.write(0, u8::BITS - self.pending_count);
        }
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bit_reader::BitReader;

    /// Verifies the bits of small fields and the zero bits at the end.
    #[test]
    fn fields_fill_the_bytes_from_the_highest_bit() {
        assert_eq!(BitWriter::default().finish(), []);
        let mut writer = BitWriter::default();
        writer.write(0b101, 3);
        writer.write(0xFFFF_FFF0, 4);
        writer.write(0, 0);
        writer.write(0x3FF, 10);
        assert_eq!(writer.finish(), [0b1010_0001, 0xFF, 0b1000_0000]);
    }

    /// Verifies that the reader gives fields of all sizes back.
    #[test]
    fn the_reader_gives_the_fields() {
        let value = |count: u32| 0x9E37_79B9u32.rotate_left(count) & ((1u64 << count) - 1) as u32;
        let mut writer = BitWriter::default();
        for count in 0..=32 {
            writer.write(value(count), count);
        }
        let bytes = writer.finish();
        assert_eq!(bytes.len(), 66);
        let mut reader = BitReader::new(&bytes);
        for count in 0..=32 {
            assert_eq!(reader.read(count), Some(value(count)), "{count} bits");
        }
    }
}
