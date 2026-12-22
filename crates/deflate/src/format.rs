//! Constants and tables of the Deflate format (RFC 1951).

/// Number of bits of the longest code of the literal/length and distance alphabets.
pub(crate) const MAXIMUM_CODE_LENGTH: usize = 15;

/// Number of bits of the longest code of the code length alphabet.
pub(crate) const MAXIMUM_CODE_LENGTH_CODE_LENGTH: usize = 7;

/// Number of symbols of the literal/length alphabet, with the reserved symbols 286 and 287.
pub(crate) const LITERAL_LENGTH_SYMBOL_COUNT: usize = 288;

/// Number of symbols of the distance alphabet, with the reserved symbols 30 and 31.
pub(crate) const DISTANCE_SYMBOL_COUNT: usize = 32;

/// Number of symbols of the code length alphabet.
pub(crate) const CODE_LENGTH_SYMBOL_COUNT: usize = 19;

/// Largest number of literal/length codes that a dynamic block declares.
pub(crate) const MAXIMUM_DECLARED_LITERAL_LENGTH_CODES: usize = 286;

/// Symbol of the literal/length alphabet that ends a block.
pub(crate) const END_OF_BLOCK_SYMBOL: usize = 256;

/// First symbol of the literal/length alphabet that starts a match.
pub(crate) const FIRST_LENGTH_SYMBOL: usize = 257;

/// Length of the shortest match.
pub(crate) const MINIMUM_MATCH_LENGTH: usize = 3;

/// Length of the longest match.
pub(crate) const MAXIMUM_MATCH_LENGTH: usize = 258;

/// Largest distance of a match.
pub(crate) const MAXIMUM_DISTANCE: usize = 32768;

/// Largest number of data bytes of a stored block.
pub(crate) const MAXIMUM_STORED_LENGTH: usize = 65535;

/// Block type of a stored block.
pub(crate) const BLOCK_TYPE_STORED: u32 = 0;

/// Block type of a block with the fixed codes.
pub(crate) const BLOCK_TYPE_FIXED: u32 = 1;

/// Block type of a block that declares its codes.
pub(crate) const BLOCK_TYPE_DYNAMIC: u32 = 2;

/// Order of the code lengths of the code length alphabet in the header of a dynamic block.
pub(crate) const CODE_LENGTH_ORDER: [u8; CODE_LENGTH_SYMBOL_COUNT] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Shortest match length of the symbols 257 to 285.
pub(crate) const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

/// Number of extra bits of the symbols 257 to 285.
pub(crate) const LENGTH_EXTRA_BITS: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Shortest distance of the distance symbols 0 to 29.
pub(crate) const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

/// Number of extra bits of the distance symbols 0 to 29.
pub(crate) const DISTANCE_EXTRA_BITS: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// Index of the length symbol for each match length. The first three entries are unused.
const LENGTH_INDEX: [u8; MAXIMUM_MATCH_LENGTH + 1] = {
    let mut indices = [0; MAXIMUM_MATCH_LENGTH + 1];
    let mut index = 0;
    while index < LENGTH_BASE.len() {
        let mut length = LENGTH_BASE[index] as usize;
        while length <= MAXIMUM_MATCH_LENGTH {
            indices[length] = index as u8;
            length += 1;
        }
        index += 1;
    }
    indices
};

/// Returns the index of a match length into the tables of the length symbols.
#[inline(always)]
pub(crate) fn length_index(length: usize) -> usize {
    usize::from(LENGTH_INDEX[length])
}

/// Returns the distance symbol of a distance from 1 to 32768.
#[inline(always)]
pub(crate) fn distance_symbol(distance: usize) -> usize {
    let value = distance as u32 - 1;
    if value < 4 {
        return value as usize;
    }
    let high_bit = value.ilog2();
    (2 * high_bit + (value >> (high_bit - 1) & 1)) as usize
}

/// Code lengths of the fixed literal/length code.
pub(crate) const FIXED_LITERAL_LENGTH_CODE_LENGTHS: [u8; LITERAL_LENGTH_SYMBOL_COUNT] = {
    let mut lengths = [8; LITERAL_LENGTH_SYMBOL_COUNT];
    let mut symbol = 144;
    while symbol < 280 {
        lengths[symbol] = if symbol < 256 { 9 } else { 7 };
        symbol += 1;
    }
    lengths
};

/// Code lengths of the fixed distance code.
pub(crate) const FIXED_DISTANCE_CODE_LENGTHS: [u8; DISTANCE_SYMBOL_COUNT] =
    [5; DISTANCE_SYMBOL_COUNT];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_ranges_are_contiguous() {
        for index in 0..27 {
            let end = LENGTH_BASE[index] + (1 << LENGTH_EXTRA_BITS[index]);
            assert_eq!(end, LENGTH_BASE[index + 1], "symbol {}", index + 257);
        }
        assert_eq!(LENGTH_BASE[27] + (1 << LENGTH_EXTRA_BITS[27]), 259);
        assert_eq!(LENGTH_BASE[28], 258);
    }

    #[test]
    fn distance_ranges_are_contiguous() {
        for index in 0..29 {
            let end = DISTANCE_BASE[index] + (1 << DISTANCE_EXTRA_BITS[index]);
            assert_eq!(end, DISTANCE_BASE[index + 1], "symbol {index}");
        }
        assert_eq!(u32::from(DISTANCE_BASE[29]) + (1 << 13), 32769);
    }

    #[test]
    fn every_length_and_distance_is_in_the_range_of_its_symbol() {
        for length in MINIMUM_MATCH_LENGTH..=MAXIMUM_MATCH_LENGTH {
            let index = length_index(length);
            let extra = length - usize::from(LENGTH_BASE[index]);
            assert!(extra < 1 << LENGTH_EXTRA_BITS[index], "length {length}");
        }
        assert_eq!(length_index(MAXIMUM_MATCH_LENGTH), 28);
        for distance in 1..=MAXIMUM_DISTANCE {
            let symbol = distance_symbol(distance);
            let extra = distance - usize::from(DISTANCE_BASE[symbol]);
            assert!(
                extra < 1 << DISTANCE_EXTRA_BITS[symbol],
                "distance {distance}"
            );
        }
    }

    #[test]
    fn fixed_code_has_the_symbol_counts_of_the_specification() {
        let count = |length| {
            FIXED_LITERAL_LENGTH_CODE_LENGTHS
                .iter()
                .filter(|&&entry| entry == length)
                .count()
        };
        assert_eq!((count(7), count(8), count(9)), (24, 152, 112));
    }
}
