//! CRC-32 of the lzip format (polynomial 0x04C11DB7, reflected).

/// Reflected polynomial of the checksum.
const POLYNOMIAL: u32 = 0xEDB8_8320;

/// Checksum of every byte value.
pub(crate) static TABLE: [u32; 256] = compute_table();

/// Computes the checksum table.
const fn compute_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut remainder = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            remainder = (remainder >> 1) ^ (POLYNOMIAL & (remainder & 1).wrapping_neg());
            bit += 1;
        }
        table[byte] = remainder;
        byte += 1;
    }
    table
}

/// Computes the CRC-32 of `data`.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(u32::MAX, |checksum, &byte| {
        (checksum >> 8) ^ TABLE[usize::from(checksum as u8 ^ byte)]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_values() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
