//! The prefix code of the hunk types in the map.

use crate::{bit_reader::BitReader, bit_writer::BitWriter};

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

/// Largest repeat count of a run.
const MAXIMUM_REPEAT_COUNT: usize = (1 << LENGTH_BITS) - 1;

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

/// The code words of a code that fits the counts of the symbols.
pub(crate) struct CodeWords {
    /// The code word and its length for each symbol. The length is zero for unused symbols.
    words: [(u32, u32); SYMBOL_COUNT],
}

impl CodeWords {
    /// Builds the shortest code for the counts of the symbols. Unused symbols get no code word.
    pub(crate) fn new(counts: &[u32; SYMBOL_COUNT]) -> Self {
        let mut words = code_lengths(counts).map(|length| (0, length));
        let mut start = 0;
        for length in (1..=MAXIMUM_CODE_LENGTH as u32).rev() {
            for (word, _) in words
                .iter_mut()
                .filter(|&&mut (_, word_length)| word_length == length)
            {
                *word = start;
                start += 1;
            }
            start /= 2;
        }
        Self { words }
    }

    /// Writes the code lengths of all symbols.
    pub(crate) fn write(&self, writer: &mut BitWriter) {
        for run in self
            .words
            .chunk_by(|(_, first), (_, second)| first == second)
        {
            let length = run[0].1;
            let mut rest = run.len();
            while rest > 0 {
                if length == RUN_ESCAPE {
                    writer.write(RUN_ESCAPE, LENGTH_BITS);
                    writer.write(RUN_ESCAPE, LENGTH_BITS);
                    rest -= 1;
                } else if rest < MINIMUM_RUN {
                    writer.write(length, LENGTH_BITS);
                    rest -= 1;
                } else {
                    let repeat_count = (rest - MINIMUM_RUN).min(MAXIMUM_REPEAT_COUNT);
                    writer.write(RUN_ESCAPE, LENGTH_BITS);
                    writer.write(length, LENGTH_BITS);
                    writer.write(repeat_count as u32, LENGTH_BITS);
                    rest -= MINIMUM_RUN + repeat_count;
                }
            }
        }
    }

    /// Writes the code word of a symbol.
    pub(crate) fn write_symbol(&self, writer: &mut BitWriter, symbol: u8) {
        let (word, length) = self.words[usize::from(symbol)];
        debug_assert_ne!(length, 0, "the symbol has a code word");
        writer.write(word, length);
    }
}

/// Returns the code lengths with the smallest total size for the counts of the symbols.
///
/// The package-merge algorithm keeps the limit of the length: each level pairs the items of the
/// level before it and adds all symbols again. The length of a symbol is the number of its
/// appearances in the first items of the last level.
fn code_lengths(counts: &[u32; SYMBOL_COUNT]) -> [u32; SYMBOL_COUNT] {
    let symbols: Vec<(u64, [u32; SYMBOL_COUNT])> = counts
        .iter()
        .enumerate()
        .filter(|&(_, &count)| count > 0)
        .map(|(symbol, &count)| {
            let mut appearances = [0; SYMBOL_COUNT];
            appearances[symbol] = 1;
            (u64::from(count), appearances)
        })
        .collect();
    if symbols.len() == 1 {
        return symbols[0].1;
    }
    let mut items = symbols.clone();
    items.sort_by_key(|&(weight, _)| weight);
    for _ in 1..MAXIMUM_CODE_LENGTH {
        let packages = items.as_chunks::<2>().0.iter().map(
            |[(first_weight, first), (second_weight, second)]| {
                let appearances = std::array::from_fn(|symbol| first[symbol] + second[symbol]);
                (first_weight + second_weight, appearances)
            },
        );
        items = packages.chain(symbols.iter().copied()).collect();
        items.sort_by_key(|&(weight, _)| weight);
    }
    let used_items = (2 * symbols.len()).saturating_sub(2);
    let mut lengths = [0; SYMBOL_COUNT];
    for (_, appearances) in &items[..used_items] {
        for (length, count) in lengths.iter_mut().zip(appearances) {
            *length += count;
        }
    }
    lengths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_image::Random;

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

    /// Writes a code and symbols, verifies the reader, and returns the code lengths.
    fn assert_round_trip(counts: [u32; SYMBOL_COUNT], symbols: &[u8]) -> [u32; SYMBOL_COUNT] {
        let code = CodeWords::new(&counts);
        let mut writer = BitWriter::default();
        code.write(&mut writer);
        for &symbol in symbols {
            code.write_symbol(&mut writer, symbol);
        }
        let bytes = writer.finish();
        let mut reader = BitReader::new(&bytes);
        let tree = CodeTree::read(&mut reader).expect("the reader accepts the code");
        for &symbol in symbols {
            assert_eq!(tree.read_symbol(&mut reader), Some(symbol));
        }
        let lengths = code.words.map(|(_, length)| length);
        let used_patterns: u32 = lengths
            .iter()
            .filter(|&&length| length > 0)
            .map(|length| TABLE_SIZE as u32 >> length)
            .sum();
        let used_symbols = counts.iter().filter(|&&count| count > 0).count();
        if used_symbols > 1 {
            assert_eq!(used_patterns, TABLE_SIZE as u32, "the code is complete");
        }
        lengths
    }

    /// Verifies the code words of one, two and sixteen symbols.
    #[test]
    fn written_codes_with_few_and_many_symbols() {
        let mut counts = [0; SYMBOL_COUNT];
        counts[10] = 7;
        let mut expected = [0; SYMBOL_COUNT];
        expected[10] = 1;
        assert_eq!(assert_round_trip(counts, &[10, 10]), expected);
        counts[0] = 1;
        expected[0] = 1;
        assert_eq!(assert_round_trip(counts, &[10, 0, 10]), expected);
        let all: Vec<u8> = (0..16).collect();
        assert_eq!(
            assert_round_trip([3; SYMBOL_COUNT], &all),
            [4; SYMBOL_COUNT]
        );
    }

    /// Verifies the limit of the code length for counts that need longer code words.
    #[test]
    fn skewed_counts_keep_the_length_limit() {
        let all: Vec<u8> = (0..16).collect();
        let doubled = assert_round_trip(std::array::from_fn(|symbol| 1 << symbol), &all);
        assert_eq!(doubled.iter().max(), Some(&8));
        assert_eq!(doubled[15], 1);
        assert!(doubled.is_sorted_by(|first, second| first >= second));
        let largest = assert_round_trip([u32::MAX; SYMBOL_COUNT], &all);
        assert_eq!(largest, [4; SYMBOL_COUNT]);
        let mut counts = [1; SYMBOL_COUNT];
        counts[3] = u32::MAX;
        assert_eq!(assert_round_trip(counts, &all)[3], 1);
    }

    /// Verifies the total size against a search over all code lengths of four symbols.
    #[test]
    fn codes_have_the_smallest_size() {
        for counts in [
            [1, 1, 1, 1],
            [9, 1, 1, 1],
            [5, 3, 1, 1],
            [1, 2, 4, 8],
            [7, 0, 2, 2],
        ] {
            let size = |lengths: &[u32]| -> u32 {
                counts
                    .iter()
                    .zip(lengths)
                    .map(|(count, length)| count * length)
                    .sum()
            };
            let mut smallest = u32::MAX;
            for index in 0..256u32 {
                let lengths: [u32; 4] =
                    std::array::from_fn(|symbol| 1 + (index >> (2 * symbol)) % 4);
                let patterns: u32 = (counts.iter().zip(lengths))
                    .filter(|&(&count, _)| count > 0)
                    .map(|(_, length)| 16 >> length)
                    .sum();
                if patterns <= 16 {
                    smallest = smallest.min(size(&lengths));
                }
            }
            let mut all_counts = [0; SYMBOL_COUNT];
            all_counts[..4].copy_from_slice(&counts);
            assert_eq!(
                size(&CodeWords::new(&all_counts).words.map(|(_, length)| length)[..4]),
                smallest
            );
        }
    }

    /// Verifies the round trip for pseudo random counts of all sizes.
    #[test]
    fn random_counts_round_trip() {
        let mut random = Random(5);
        for _ in 0..500 {
            let counts: [u32; SYMBOL_COUNT] = std::array::from_fn(|_| {
                let size = random.below(33);
                (random.below(1 << 31) as u64 >> (32 - size).min(31)) as u32
            });
            let symbols: Vec<u8> = (0..16)
                .filter(|&symbol| counts[usize::from(symbol)] > 0)
                .collect();
            if !symbols.is_empty() {
                assert!(
                    assert_round_trip(counts, &symbols)
                        .iter()
                        .all(|&length| length <= 8)
                );
            }
        }
    }
}
