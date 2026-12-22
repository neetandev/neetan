//! FLAC CRCs and RFC 1321 MD5. MD5 here checks accidental corruption only.

/// Update the FLAC header CRC with one byte.
pub(crate) fn crc8(mut checksum: u8, byte: u8) -> u8 {
    checksum ^= byte;
    for _ in 0..8 {
        checksum = (checksum << 1) ^ if checksum & 0x80 != 0 { 0x07 } else { 0 };
    }
    checksum
}

/// Build the FLAC frame CRC table.
const fn crc16_table() -> [u16; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut checksum = (index as u16) << 8;
        let mut bit_index = 0;
        while bit_index < 8 {
            checksum = (checksum << 1) ^ if checksum & 0x8000 != 0 { 0x8005 } else { 0 };
            bit_index += 1;
        }
        table[index] = checksum;
        index += 1;
    }
    table
}

/// Precomputed FLAC frame CRC values.
const CRC16_TABLE: [u16; 256] = crc16_table();

/// Update the FLAC frame CRC with one byte.
pub(crate) fn crc16(checksum: u16, byte: u8) -> u16 {
    (checksum << 8) ^ CRC16_TABLE[usize::from((checksum >> 8) as u8 ^ byte)]
}

/// Build CRC tables for eight successive byte positions.
const fn crc16_slices() -> [[u16; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    tables[0] = CRC16_TABLE;
    let mut position = 1;

    while position < 8 {
        let mut index = 0;
        while index < 256 {
            let previous = tables[position - 1][index];
            tables[position][index] = (previous << 8) ^ CRC16_TABLE[(previous >> 8) as usize];
            index += 1;
        }
        position += 1;
    }

    tables
}

/// CRC contributions for eight successive byte positions.
const CRC16_SLICES: [[u16; 256]; 8] = crc16_slices();

/// Update the frame CRC with a committed input span.
pub(crate) fn crc16_bytes(mut checksum: u16, input: &[u8]) -> u16 {
    let (blocks, remaining) = input.as_chunks::<8>();
    for block in blocks {
        checksum = CRC16_SLICES[7][usize::from(block[0] ^ (checksum >> 8) as u8)]
            ^ CRC16_SLICES[6][usize::from(block[1] ^ checksum as u8)]
            ^ CRC16_SLICES[5][usize::from(block[2])]
            ^ CRC16_SLICES[4][usize::from(block[3])]
            ^ CRC16_SLICES[3][usize::from(block[4])]
            ^ CRC16_SLICES[2][usize::from(block[5])]
            ^ CRC16_SLICES[1][usize::from(block[6])]
            ^ CRC16_SLICES[0][usize::from(block[7])];
    }

    remaining
        .iter()
        .fold(checksum, |checksum, &byte| crc16(checksum, byte))
}

/// An incremental MD5 state.
#[derive(Clone, Debug)]
pub(crate) struct Md5 {
    state: [u32; 4],
    bytes: u64,
    block: [u8; 64],
    used: usize,
}

impl Md5 {
    /// Create an MD5 state with the RFC 1321 initial values.
    pub(crate) fn new() -> Self {
        Self {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476],
            bytes: 0,
            block: [0; 64],
            used: 0,
        }
    }

    /// Add bytes to the MD5 message.
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        self.bytes = self.bytes.wrapping_add(input.len() as u64);
        if self.used != 0 {
            let count = input.len().min(64 - self.used);
            self.block[self.used..self.used + count].copy_from_slice(&input[..count]);
            self.used += count;
            input = &input[count..];

            if self.used != 64 {
                return;
            }

            Self::compress(&mut self.state, &self.block);
            self.used = 0;
        }

        let (blocks, remaining) = input.as_chunks::<64>();
        for block in blocks {
            Self::compress(&mut self.state, block);
        }

        self.block[..remaining.len()].copy_from_slice(remaining);
        self.used = remaining.len();
    }

    /// Add MD5 padding and return the digest.
    pub(crate) fn finish(mut self) -> [u8; 16] {
        let bits = self.bytes.wrapping_mul(8).to_le_bytes();
        self.update(&[0x80]);
        let zeroes = [0; 64];
        let padding = (56 + 64 - self.used) % 64;
        self.update(&zeroes[..padding]);
        self.update(&bits);
        let mut result = [0; 16];
        for (bytes, word) in result.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        result
    }

    /// Process one complete MD5 block.
    fn compress(state: &mut [u32; 4], block: &[u8; 64]) {
        /// RFC 1321 constants for each round.
        const MD5_CONSTANTS: [u32; 64] = [
            0xD76AA478, 0xE8C7B756, 0x242070DB, 0xC1BDCEEE, 0xF57C0FAF, 0x4787C62A, 0xA8304613,
            0xFD469501, 0x698098D8, 0x8B44F7AF, 0xFFFF5BB1, 0x895CD7BE, 0x6B901122, 0xFD987193,
            0xA679438E, 0x49B40821, 0xF61E2562, 0xC040B340, 0x265E5A51, 0xE9B6C7AA, 0xD62F105D,
            0x02441453, 0xD8A1E681, 0xE7D3FBC8, 0x21E1CDE6, 0xC33707D6, 0xF4D50D87, 0x455A14ED,
            0xA9E3E905, 0xFCEFA3F8, 0x676F02D9, 0x8D2A4C8A, 0xFFFA3942, 0x8771F681, 0x6D9D6122,
            0xFDE5380C, 0xA4BEEA44, 0x4BDECFA9, 0xF6BB4B60, 0xBEBFBC70, 0x289B7EC6, 0xEAA127FA,
            0xD4EF3085, 0x04881D05, 0xD9D4D039, 0xE6DB99E5, 0x1FA27CF8, 0xC4AC5665, 0xF4292244,
            0x432AFF97, 0xAB9423A7, 0xFC93A039, 0x655B59C3, 0x8F0CCC92, 0xFFEFF47D, 0x85845DD1,
            0x6FA87E4F, 0xFE2CE6E0, 0xA3014314, 0x4E0811A1, 0xF7537E82, 0xBD3AF235, 0x2AD7D2BB,
            0xEB86D391,
        ];

        /// RFC 1321 rotation counts for each round.
        const MD5_ROTATIONS: [[u32; 4]; 4] = [
            [7, 12, 17, 22],
            [5, 9, 14, 20],
            [4, 11, 16, 23],
            [6, 10, 15, 21],
        ];
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0.iter()) {
            *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }

        let [mut first, mut second, mut third, mut fourth] = *state;

        macro_rules! round {
            ($index:expr) => {{
                let (mix, word_index) = match $index / 16 {
                    0 => ((second & third) | (!second & fourth), $index),
                    1 => ((fourth & second) | (!fourth & third), (5 * $index + 1) % 16),
                    2 => (second ^ third ^ fourth, (3 * $index + 5) % 16),
                    _ => (third ^ (second | !fourth), (7 * $index) % 16),
                };
                let next = second.wrapping_add(
                    first
                        .wrapping_add(mix)
                        .wrapping_add(MD5_CONSTANTS[$index])
                        .wrapping_add(words[word_index])
                        .rotate_left(MD5_ROTATIONS[$index / 16][$index % 4]),
                );

                first = fourth;
                fourth = third;
                third = second;
                second = next;
            }};
        }

        round!(0);
        round!(1);
        round!(2);
        round!(3);
        round!(4);
        round!(5);
        round!(6);
        round!(7);
        round!(8);
        round!(9);
        round!(10);
        round!(11);
        round!(12);
        round!(13);
        round!(14);
        round!(15);

        round!(16);
        round!(17);
        round!(18);
        round!(19);
        round!(20);
        round!(21);
        round!(22);
        round!(23);
        round!(24);
        round!(25);
        round!(26);
        round!(27);
        round!(28);
        round!(29);
        round!(30);
        round!(31);

        round!(32);
        round!(33);
        round!(34);
        round!(35);
        round!(36);
        round!(37);
        round!(38);
        round!(39);
        round!(40);
        round!(41);
        round!(42);
        round!(43);
        round!(44);
        round!(45);
        round!(46);
        round!(47);

        round!(48);
        round!(49);
        round!(50);
        round!(51);
        round!(52);
        round!(53);
        round!(54);
        round!(55);
        round!(56);
        round!(57);
        round!(58);
        round!(59);
        round!(60);
        round!(61);
        round!(62);
        round!(63);
        for (slot, word) in state.iter_mut().zip([first, second, third, fourth]) {
            *slot = slot.wrapping_add(word);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check the standard CRC reference values.
    #[test]
    fn known_crc_answers() {
        assert_eq!(
            b"123456789"
                .iter()
                .fold(0, |checksum, &byte| crc8(checksum, byte)),
            0xF4
        );
        assert_eq!(
            b"123456789"
                .iter()
                .fold(0, |checksum, &byte| crc16(checksum, byte)),
            0xFEE8
        );
    }

    /// Compare batched CRC updates with the byte recurrence at every boundary.
    #[test]
    fn crc_batches_match_byte_updates() {
        let input: [u8; 257] = core::array::from_fn(|index| (index * 179 + 53) as u8);
        for initial in [0, 1, 0x1234, 0x8000, 0xFFFF] {
            for length in 0..=input.len() {
                let input = &input[..length];
                let expected = input
                    .iter()
                    .fold(initial, |checksum, &byte| crc16(checksum, byte));
                assert_eq!(crc16_bytes(initial, input), expected);

                for split in 0..=length {
                    assert_eq!(
                        crc16_bytes(crc16_bytes(initial, &input[..split]), &input[split..]),
                        expected
                    );
                }
            }
        }
    }

    /// Check complete blocks and partial buffers against an independent digest.
    #[test]
    fn md5_direct_blocks_match_chunked_updates() {
        let input: [u8; 10000] = core::array::from_fn(|index| (index * 179 + 53) as u8);
        let expected = [
            0x7D, 0xCD, 0xC0, 0x4D, 0x34, 0xBE, 0x27, 0x0C, 0xA2, 0x5D, 0xB4, 0x81, 0x08, 0xDA,
            0xF2, 0xB2,
        ];

        for size in [1, 3, 63, 64, 65, 127, 128, 129, 4096, 10000] {
            let mut digest = Md5::new();
            for chunk in input.chunks(size) {
                digest.update(chunk);
            }
            assert_eq!(digest.finish(), expected);
        }
    }

    /// Check the RFC 1321 digests with different chunk sizes.
    #[test]
    fn rfc1321_answers_and_chunking() {
        for (input, expected) in [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
        ] {
            for size in 1..=80 {
                let mut md5 = Md5::new();
                for part in input.as_bytes().chunks(size) {
                    md5.update(part);
                }

                let result = md5.finish();
                for (index, byte) in result.into_iter().enumerate() {
                    assert_eq!(
                        byte,
                        u8::from_str_radix(&expected[2 * index..2 * index + 2], 16).unwrap()
                    );
                }
            }
        }
    }
}
