//! The CRC-16 of the hunks and of the map (polynomial 0x1021, start value 0xFFFF).

/// Generator polynomial of the checksum without its highest term.
const POLYNOMIAL: u16 = 0x1021;

/// Number of input bytes of one table step.
const SLICE_LENGTH: usize = 16;

/// Checksum tables. Table `n` holds the effect of a byte with `n` bytes after it.
static TABLES: [[u16; 256]; SLICE_LENGTH] = compute_tables();

/// Computes the checksum tables.
const fn compute_tables() -> [[u16; 256]; SLICE_LENGTH] {
    let mut tables = [[0u16; 256]; SLICE_LENGTH];
    let mut byte = 0;
    while byte < 256 {
        let mut remainder = (byte as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            remainder = (remainder << 1) ^ (POLYNOMIAL * (remainder >> 15));
            bit += 1;
        }
        tables[0][byte] = remainder;
        byte += 1;
    }
    let mut slice = 1;
    while slice < SLICE_LENGTH {
        let mut byte = 0;
        while byte < 256 {
            let previous = tables[slice - 1][byte];
            tables[slice][byte] = (previous << 8) ^ tables[0][(previous >> 8) as usize];
            byte += 1;
        }
        slice += 1;
    }
    tables
}

/// The state of a checksum over data in several parts.
#[derive(Clone, Copy)]
pub(crate) struct Checksum(u16);

impl Checksum {
    /// Creates the checksum of no data.
    pub(crate) fn new() -> Self {
        Self(0xFFFF)
    }

    /// Appends data.
    pub(crate) fn update(&mut self, data: &[u8]) {
        let mut state = self.0;
        let (chunks, rest) = data.as_chunks::<SLICE_LENGTH>();
        for chunk in chunks {
            let mut mixed = *chunk;
            mixed[0] ^= (state >> 8) as u8;
            mixed[1] ^= state as u8;
            state = 0;
            for (index, &byte) in mixed.iter().enumerate() {
                state ^= TABLES[SLICE_LENGTH - 1 - index][usize::from(byte)];
            }
        }
        for &byte in rest {
            state = (state << 8) ^ TABLES[0][usize::from((state >> 8) as u8 ^ byte)];
        }
        self.0 = state;
    }

    /// Returns the checksum of all data.
    pub(crate) fn value(self) -> u16 {
        self.0
    }
}

/// Returns the checksum of a slice.
pub(crate) fn checksum(data: &[u8]) -> u16 {
    let mut checksum = Checksum::new();
    checksum.update(data);
    checksum.value()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies the published check value of the checksum.
    #[test]
    fn check_value() {
        assert_eq!(checksum(b""), 0xFFFF);
        assert_eq!(checksum(b"123456789"), 0x29B1);
    }

    /// Verifies all lengths around the table step against a division bit by bit.
    #[test]
    fn slices_agree_with_the_division() {
        let data: Vec<u8> = (0..100u32)
            .map(|index| (index * index * 37) as u8)
            .collect();
        for length in 0..data.len() {
            let mut expected = 0xFFFFu16;
            for &byte in &data[..length] {
                expected ^= u16::from(byte) << 8;
                for _ in 0..8 {
                    let carry = expected & 0x8000 != 0;
                    expected <<= 1;
                    if carry {
                        expected ^= POLYNOMIAL;
                    }
                }
            }
            assert_eq!(checksum(&data[..length]), expected, "length {length}");
            let mut parts = Checksum::new();
            for part in data[..length].chunks(23) {
                parts.update(part);
            }
            assert_eq!(parts.value(), expected, "length {length} in parts");
        }
    }
}
