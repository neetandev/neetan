//! The prefix code of the hunk types in the map.

use crate::bit_reader::BitReader;

/// Number of symbols of the code.
pub(crate) const SYMBOL_COUNT: usize = 16;

/// Largest number of bits of a code word.
const MAXIMUM_CODE_LENGTH: usize = 8;

/// Number of entries of the lookup table.
const TABLE_SIZE: usize = 1 << MAXIMUM_CODE_LENGTH;

/// Number of bits of a code length and of a repeat count in the stored form.
const LENGTH_BITS: u32 = 4;

/// Code length that introduces a run. Two of them are a single code length of 1.
const RUN_ESCAPE: u32 = 1;

/// Length of the run with the repeat count 0.
const MINIMUM_RUN: usize = 3;

/// A lookup table of the code words.
pub(crate) struct CodeTree {
    /// The symbol and the length of the code word at the start of each bit pattern. The length is
    /// zero for patterns without a code word.
    table: [(u8, u8); TABLE_SIZE],
}

impl CodeTree {
    /// Reads the code lengths of all symbols and builds the code.
    ///
    /// Longer code words come first in the order of the bit patterns. Symbols with the same length
    /// have ascending code words. Returns `None` for an invalid code.
    pub(crate) fn read(reader: &mut BitReader<'_>) -> Option<Self> {
        let lengths = read_code_lengths(reader)?;
        let mut table = [(0, 0); TABLE_SIZE];
        let mut start = 0;
        for length in (1..=MAXIMUM_CODE_LENGTH).rev() {
            let patterns = 1 << (MAXIMUM_CODE_LENGTH - length);
            // The code words of this length start at a multiple of their number of patterns.
            if start % patterns != 0 {
                return None;
            }
            for (symbol, _) in lengths
                .iter()
                .enumerate()
                .filter(|&(_, &symbol_length)| usize::from(symbol_length) == length)
            {
                let end = start + patterns;
                table
                    .get_mut(start..end)?
                    .fill((symbol as u8, length as u8));
                start = end;
            }
        }
        Some(Self { table })
    }

    /// Reads one symbol. Returns `None` for a bit pattern without a code word and at the end of
    /// the input.
    pub(crate) fn read_symbol(&self, reader: &mut BitReader<'_>) -> Option<u8> {
        let (symbol, length) = self.table[reader.peek(MAXIMUM_CODE_LENGTH as u32) as usize];
        if length == 0 {
            return None;
        }
        reader.skip(u32::from(length))?;
        Some(symbol)
    }
}

/// Reads the code lengths of all symbols. A length of zero marks a symbol without a code word.
fn read_code_lengths(reader: &mut BitReader<'_>) -> Option<[u8; SYMBOL_COUNT]> {
    let mut lengths = [0; SYMBOL_COUNT];
    let mut symbol = 0;
    while symbol < SYMBOL_COUNT {
        let mut length = reader.read(LENGTH_BITS)?;
        let mut run = 1;
        if length == RUN_ESCAPE {
            length = reader.read(LENGTH_BITS)?;
            if length != RUN_ESCAPE {
                run = reader.read(LENGTH_BITS)? as usize + MINIMUM_RUN;
            }
        }
        if length as usize > MAXIMUM_CODE_LENGTH {
            return None;
        }
        lengths.get_mut(symbol..symbol + run)?.fill(length as u8);
        symbol += run;
    }
    Some(lengths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_image::BitWriter;

    /// Reads a code from the stored form of code lengths.
    fn read_tree(fields: &[u32]) -> Option<CodeTree> {
        let mut writer = BitWriter::default();
        for &field in fields {
            writer.write(field, LENGTH_BITS);
        }
        CodeTree::read(&mut BitReader::new(&writer.finish()))
    }

    /// Verifies that longer code words have the lower bit patterns.
    #[test]
    fn code_words_of_a_small_code() {
        // Symbols 0 and 2 have two bits and symbol 1 has one bit.
        let tree = read_tree(&[2, 1, 1, 2, 1, 0, 10]).unwrap();
        let mut reader = BitReader::new(&[0b0001_1000]);
        for expected in [0, 2, 1, 0] {
            assert_eq!(tree.read_symbol(&mut reader), Some(expected));
        }
    }

    /// Verifies a code with a single symbol and the error for the unused bit pattern.
    #[test]
    fn a_single_code_word() {
        let tree = read_tree(&[1, 1, 1, 0, 12]).unwrap();
        let mut reader = BitReader::new(&[0b0010_0000]);
        assert_eq!(tree.read_symbol(&mut reader), Some(0));
        assert_eq!(tree.read_symbol(&mut reader), Some(0));
        assert_eq!(tree.read_symbol(&mut reader), None);
    }

    /// Verifies the refusal of codes with too many or too long code words, of runs past the last
    /// symbol, and of a cut input.
    #[test]
    fn invalid_codes_are_refused() {
        assert!(read_tree(&[4, 1, 4, 12]).is_some());
        // Sixteen code words of two bits, three of one bit, and a gap between two lengths.
        assert!(read_tree(&[1, 2, 13]).is_none());
        assert!(read_tree(&[1, 1, 1, 1, 1, 1, 1, 0, 10]).is_none());
        assert!(read_tree(&[2, 1, 1, 1, 0, 11]).is_none());
        assert!(read_tree(&[9, 1, 0, 12]).is_none());
        assert!(read_tree(&[1, 4, 14]).is_none());
        assert!(read_tree(&[4, 1, 4]).is_none());
    }
}
