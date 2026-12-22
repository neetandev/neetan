//! CRC-32 of the gzip format (polynomial 0x04C11DB7, reflected).

/// Reflected polynomial of the checksum.
const POLYNOMIAL: u32 = 0xEDB8_8320;

/// Number of input bytes of one table step.
const SLICE_LENGTH: usize = 16;

/// Checksum tables. Table `n` holds the effect of a byte with `n` zero bytes after it.
static TABLES: [[u32; 256]; SLICE_LENGTH] = compute_tables();

/// Computes the checksum tables.
const fn compute_tables() -> [[u32; 256]; SLICE_LENGTH] {
    let mut tables = [[0u32; 256]; SLICE_LENGTH];
    let mut byte = 0;
    while byte < 256 {
        let mut remainder = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            remainder = (remainder >> 1) ^ (POLYNOMIAL & (remainder & 1).wrapping_neg());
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
            tables[slice][byte] = (previous >> 8) ^ tables[0][(previous & 0xFF) as usize];
            byte += 1;
        }
        slice += 1;
    }
    tables
}

/// Computes the CRC-32 of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut checksum = u32::MAX;
    let (chunks, rest) = data.as_chunks::<SLICE_LENGTH>();
    for chunk in chunks {
        let mut mixed = *chunk;
        for (byte, state) in mixed.iter_mut().zip(checksum.to_le_bytes()) {
            *byte ^= state;
        }
        checksum = 0;
        for (index, &byte) in mixed.iter().enumerate() {
            checksum ^= TABLES[SLICE_LENGTH - 1 - index][usize::from(byte)];
        }
    }
    for &byte in rest {
        checksum = (checksum >> 8) ^ TABLES[0][usize::from(checksum as u8 ^ byte)];
    }
    !checksum
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Computes the checksum bit by bit.
    fn crc32_bitwise(data: &[u8]) -> u32 {
        let mut checksum = u32::MAX;
        for &byte in data {
            checksum ^= u32::from(byte);
            for _ in 0..8 {
                checksum = (checksum >> 1) ^ if checksum & 1 != 0 { POLYNOMIAL } else { 0 };
            }
        }
        !checksum
    }

    #[test]
    fn check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn empty_input() {
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn every_length_agrees_with_the_bitwise_definition() {
        let data: Vec<u8> = (0..100u32).map(|index| (index * 151 + 7) as u8).collect();
        for length in 0..=data.len() {
            assert_eq!(
                crc32(&data[..length]),
                crc32_bitwise(&data[..length]),
                "length {length}"
            );
        }
    }
}
