//! Buffered writes of FLAC bit fields.

use alloc::vec::Vec;

/// A writer with a 64-bit reservoir and preallocated output.
pub(super) struct Writer<'a> {
    pub bytes: &'a mut Vec<u8>,
    reservoir: u64,
    used: u8,
}

impl<'a> Writer<'a> {
    /// Start at a byte boundary.
    pub fn new(bytes: &'a mut Vec<u8>) -> Self {
        Self {
            bytes,
            reservoir: 0,
            used: 0,
        }
    }

    /// Append the low bits in network order.
    pub fn write(&mut self, mut value: u64, mut width: u8) {
        while width != 0 {
            let count = width.min(64 - self.used);
            let shift = width - count;
            let mask = u64::MAX >> (64 - count);

            self.reservoir |= ((value >> shift) & mask) << (64 - self.used - count);
            self.used += count;
            width -= count;

            if self.used == 64 {
                self.bytes.extend_from_slice(&self.reservoir.to_be_bytes());

                self.reservoir = 0;
                self.used = 0;
            }

            if width != 0 {
                value &= u64::MAX >> (64 - width);
            }
        }
    }

    /// Append zero bits and a unary terminator.
    pub fn unary(&mut self, mut zeroes: u64) {
        while zeroes >= 64 {
            self.write(0, 64);
            zeroes -= 64;
        }

        self.write(0, zeroes as u8);
        self.write(1, 1);
    }

    /// Append one Rice partition with a common parameter.
    pub fn rice(&mut self, residuals: &[i64], parameter: u8) {
        let mask = (1u64 << parameter) - 1;
        for &residual in residuals {
            let folded = ((residual << 1) ^ (residual >> 63)) as u64;
            let zeroes = folded >> parameter;
            let width = zeroes + 1 + u64::from(parameter);
            if width <= 64 {
                let value = (1 << parameter) | (folded & mask);
                let available = 64 - self.used;
                if width < u64::from(available) {
                    self.used += width as u8;
                    self.reservoir |= value << (64 - self.used);
                } else {
                    let remaining = width as u8 - available;
                    self.reservoir |= value >> remaining;
                    self.bytes.extend_from_slice(&self.reservoir.to_be_bytes());
                    self.used = remaining;
                    self.reservoir = if remaining == 0 {
                        0
                    } else {
                        value << (64 - remaining)
                    };
                }
            } else {
                self.unary(zeroes);
                self.write(folded, parameter);
            }
        }
    }

    /// Pad with zero bits and empty the reservoir.
    pub fn align(&mut self) {
        let count = usize::from(self.used.div_ceil(8));
        self.bytes
            .extend_from_slice(&self.reservoir.to_be_bytes()[..count]);

        self.reservoir = 0;
        self.used = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compare Rice partitions with separate unary and remainder fields.
    #[test]
    fn rice_partitions_match_generic_fields() {
        for offset in 0..64 {
            for parameter in 0..=30 {
                let mut residuals = alloc::vec![0, -1, 1];
                for quotient in [0u64, 1, 62, 63, 64, 65, 127] {
                    let folded = (quotient << parameter) | ((1 << parameter) - 1);
                    if folded <= 4_294_967_294 {
                        residuals.push(((folded >> 1) as i64) ^ -((folded & 1) as i64));
                    }
                }
                let mut expected = Vec::new();
                let mut actual = Vec::new();
                let mut generic = Writer::new(&mut expected);
                generic.write(0, offset);
                for &residual in &residuals {
                    let folded = ((residual << 1) ^ (residual >> 63)) as u64;
                    generic.unary(folded >> parameter);
                    generic.write(folded, parameter);
                }
                generic.align();
                let mut partition = Writer::new(&mut actual);
                partition.write(0, offset);
                partition.rice(&residuals, parameter);
                partition.align();
                assert_eq!(actual, expected, "offset {offset}, parameter {parameter}");
            }
        }
    }

    /// Compare every reservoir boundary with an independent bit-at-a-time writer.
    #[test]
    fn writes_fields_across_every_reservoir_boundary() {
        for offset in 0..64 {
            let mut bytes = Vec::with_capacity(4096);
            let mut expected = Vec::new();
            let mut writer = Writer::new(&mut bytes);

            writer.write(0, offset);
            expected.resize(usize::from(offset), false);
            for width in 0..=64 {
                let value = 0xA5F0_1234_5678_9ABCu64.rotate_left(u32::from(width));
                writer.write(value, width);
                for shift in (0..width).rev() {
                    expected.push(value & (1 << shift) != 0);
                }
            }

            for count in [0, 1, 7, 63, 64, 65, 129] {
                writer.unary(count);
                expected.resize(expected.len() + count as usize, false);
                expected.push(true);
            }
            writer.align();

            expected.resize(expected.len().div_ceil(8) * 8, false);
            let expected: Vec<u8> = expected
                .as_chunks::<8>()
                .0
                .iter()
                .map(|bits| {
                    bits.iter()
                        .fold(0, |byte, &bit| (byte << 1) | u8::from(bit))
                })
                .collect();
            assert_eq!(bytes, expected, "offset {offset}");
        }
    }
}
