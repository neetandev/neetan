//! Lookup tables that decode one symbol per step.
//!
//! The next bits of the input index the primary table. An entry covers the whole code when the
//! code fits into the primary bits. The entry of a longer code points to a subtable, which the
//! bits after the primary bits index.
//!
//! Layout of an entry:
//!
//! - Bits 0 to 7: number of bits to consume, with the extra bits of the symbol.
//! - Bits 8 to 11: number of code bits before the extra bits. In a pointer to a subtable the
//!   number of index bits of the subtable.
//! - Bit 12: pointer to a subtable.
//! - Bit 13: end of block.
//! - Bit 14: unused code or reserved symbol.
//! - Bit 15: literal.
//! - Bits 16 to 31: literal, base of the length or distance, value of a code length symbol, or
//!   start of the subtable.

use crate::{
    DecodeError,
    format::{
        CODE_LENGTH_SYMBOL_COUNT, DISTANCE_BASE, DISTANCE_EXTRA_BITS, DISTANCE_SYMBOL_COUNT,
        END_OF_BLOCK_SYMBOL, FIRST_LENGTH_SYMBOL, LENGTH_BASE, LENGTH_EXTRA_BITS,
        LITERAL_LENGTH_SYMBOL_COUNT, MAXIMUM_CODE_LENGTH,
    },
};

/// Flag of an entry that points to a subtable.
pub(crate) const SUBTABLE: u32 = 1 << 12;

/// Flag of the entry of the end of block symbol.
pub(crate) const END_OF_BLOCK: u32 = 1 << 13;

/// Flag of an entry without a valid symbol.
pub(crate) const INVALID: u32 = 1 << 14;

/// Flag of a literal.
pub(crate) const LITERAL: u32 = 1 << 15;

/// Position of the value in an entry.
pub(crate) const VALUE_SHIFT: u32 = 16;

/// Position of the number of code bits in an entry.
const CODE_BITS_SHIFT: u32 = 8;

/// Entry of an unused code. It consumes one bit.
const UNUSED_CODE: u32 = INVALID | 1 << CODE_BITS_SHIFT | 1;

/// Entries of the literal/length symbols without their code length.
pub(crate) static LITERAL_LENGTH_SYMBOLS: [u32; LITERAL_LENGTH_SYMBOL_COUNT] = {
    let mut entries = [INVALID; LITERAL_LENGTH_SYMBOL_COUNT];
    let mut literal = 0;
    while literal < END_OF_BLOCK_SYMBOL {
        entries[literal] = LITERAL | (literal as u32) << VALUE_SHIFT;
        literal += 1;
    }
    entries[END_OF_BLOCK_SYMBOL] = END_OF_BLOCK;
    let mut index = 0;
    while index < LENGTH_BASE.len() {
        entries[FIRST_LENGTH_SYMBOL + index] =
            (LENGTH_BASE[index] as u32) << VALUE_SHIFT | LENGTH_EXTRA_BITS[index] as u32;
        index += 1;
    }
    entries
};

/// Entries of the distance symbols without their code length.
pub(crate) static DISTANCE_SYMBOLS: [u32; DISTANCE_SYMBOL_COUNT] = {
    let mut entries = [INVALID; DISTANCE_SYMBOL_COUNT];
    let mut index = 0;
    while index < DISTANCE_BASE.len() {
        entries[index] =
            (DISTANCE_BASE[index] as u32) << VALUE_SHIFT | DISTANCE_EXTRA_BITS[index] as u32;
        index += 1;
    }
    entries
};

/// Entries of the code length symbols without their code length.
pub(crate) static CODE_LENGTH_SYMBOLS: [u32; CODE_LENGTH_SYMBOL_COUNT] = {
    let mut entries = [0; CODE_LENGTH_SYMBOL_COUNT];
    let mut symbol = 0;
    while symbol < CODE_LENGTH_SYMBOL_COUNT {
        entries[symbol] = (symbol as u32) << VALUE_SHIFT;
        symbol += 1;
    }
    entries
};

/// Rule for a set of code lengths that leaves codes unused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IncompleteCode {
    /// Every code must have a symbol.
    Rejected,
    /// A set without any code and a set with a single code of one bit are valid.
    AtMostOneCode,
}

/// Decode table with `SIZE` entries, a power of two, for the primary table and all subtables.
pub(crate) struct DecodeTable<const PRIMARY_BITS: usize, const SIZE: usize> {
    /// The primary table, followed by the subtables.
    entries: [u32; SIZE],
}

impl<const PRIMARY_BITS: usize, const SIZE: usize> DecodeTable<PRIMARY_BITS, SIZE> {
    /// Mask of the index into the whole table. The largest table is smaller than `SIZE`.
    const INDEX_MASK: usize = {
        assert!(SIZE.is_power_of_two() && SIZE >= 1 << PRIMARY_BITS);
        SIZE - 1
    };

    /// Mask of the index into the primary table.
    const PRIMARY_MASK: usize = (1 << PRIMARY_BITS) - 1;

    /// Creates a table without any code.
    pub(crate) const fn new() -> Self {
        Self {
            entries: [UNUSED_CODE; SIZE],
        }
    }

    /// Returns the primary entry for the next input bits.
    #[inline(always)]
    pub(crate) fn primary_entry(&self, bits: u64) -> u32 {
        self.entries[bits as usize & Self::PRIMARY_MASK]
    }

    /// Returns the entry of the subtable of `pointer`. `bits` starts after the primary bits.
    #[inline(always)]
    pub(crate) fn subtable_entry(&self, pointer: u32, bits: u64) -> u32 {
        let index = (pointer >> VALUE_SHIFT) as usize + low_bits(bits, code_bits(pointer)) as usize;
        self.entries[index & Self::INDEX_MASK]
    }

    /// Builds the table of the canonical code with the given code lengths. `symbols` holds the
    /// entry of each symbol without its code length.
    pub(crate) fn build(
        &mut self,
        code_lengths: &[u8],
        symbols: &[u32],
        incomplete_code: IncompleteCode,
    ) -> Result<(), DecodeError> {
        let mut counts = [0u16; MAXIMUM_CODE_LENGTH + 1];
        for &length in code_lengths {
            counts[usize::from(length & 15)] += 1;
        }

        let mut unused_codes = 1i32;
        for &count in &counts[1..] {
            unused_codes = 2 * unused_codes - i32::from(count);
            if unused_codes < 0 {
                return Err(DecodeError::InvalidCodeLengths);
            }
        }
        let coded_symbols = code_lengths.len() - usize::from(counts[0]);
        if unused_codes > 0 {
            let valid = match incomplete_code {
                IncompleteCode::Rejected => false,
                IncompleteCode::AtMostOneCode => {
                    coded_symbols == 0 || (coded_symbols == 1 && counts[1] == 1)
                }
            };
            if !valid {
                return Err(DecodeError::InvalidCodeLengths);
            }
            self.entries[..1 << PRIMARY_BITS].fill(UNUSED_CODE);
            if let Some(symbol) = code_lengths.iter().position(|&length| length == 1) {
                let entry = with_code_bits(symbols[symbol], 1);
                for slot in self.entries[..1 << PRIMARY_BITS].iter_mut().step_by(2) {
                    *slot = entry;
                }
            }
            return Ok(());
        }

        let mut offsets = [0u16; MAXIMUM_CODE_LENGTH + 1];
        for length in 1..=MAXIMUM_CODE_LENGTH {
            offsets[length] = offsets[length - 1] + counts[length - 1];
        }
        let mut sorted_entries = [0u32; LITERAL_LENGTH_SYMBOL_COUNT];
        for (&length, &symbol) in code_lengths.iter().zip(symbols) {
            let offset = &mut offsets[usize::from(length & 15)];
            sorted_entries[usize::from(*offset)] = symbol;
            *offset += 1;
        }
        let mut sorted_entries = sorted_entries[usize::from(counts[0])..].iter();

        // Codes are kept with their first bit in bit 0. A longer code starts with the same
        // value, since the new last bit is zero.
        let mut code = 0usize;
        for (length, &count) in counts.iter().enumerate().take(PRIMARY_BITS + 1).skip(1) {
            let half = 1 << (length - 1);
            self.entries.copy_within(..half, half);
            for &symbol in sorted_entries.by_ref().take(usize::from(count)) {
                self.entries[code & Self::PRIMARY_MASK] = with_code_bits(symbol, length);
                code = next_code(code, length);
            }
        }

        let mut table_end = 1 << PRIMARY_BITS;
        let mut subtable_start = 0;
        let mut subtable_bits = 0;
        let mut subtable_prefix = usize::MAX;
        for length in PRIMARY_BITS + 1..=MAXIMUM_CODE_LENGTH {
            while counts[length] > 0
                && let Some(&symbol) = sorted_entries.next()
            {
                let prefix = code & Self::PRIMARY_MASK;
                if prefix != subtable_prefix {
                    subtable_prefix = prefix;
                    subtable_start = table_end;
                    subtable_bits = subtable_index_bits(&counts, length, PRIMARY_BITS);
                    table_end += 1 << subtable_bits;
                    self.entries[prefix] = SUBTABLE
                        | (subtable_start as u32) << VALUE_SHIFT
                        | (subtable_bits as u32) << CODE_BITS_SHIFT
                        | PRIMARY_BITS as u32;
                }
                let entry = with_code_bits(symbol, length - PRIMARY_BITS);
                let mut index = code >> PRIMARY_BITS;
                while index < 1 << subtable_bits {
                    self.entries[(subtable_start + index) & Self::INDEX_MASK] = entry;
                    index += 1 << (length - PRIMARY_BITS);
                }
                counts[length] -= 1;
                code = next_code(code, length);
            }
        }
        debug_assert!(
            table_end <= SIZE,
            "the decode table has {table_end} entries"
        );
        Ok(())
    }
}

/// Returns the number of index bits of a subtable whose first code has `length` bits. `counts`
/// holds the number of codes that are left for each length.
fn subtable_index_bits(
    counts: &[u16; MAXIMUM_CODE_LENGTH + 1],
    length: usize,
    primary_bits: usize,
) -> usize {
    let mut bits = length - primary_bits;
    let mut open_codes = 1i32 << bits;
    for &count in &counts[length..] {
        open_codes -= i32::from(count);
        if open_codes <= 0 {
            break;
        }
        open_codes *= 2;
        bits += 1;
    }
    bits.min(MAXIMUM_CODE_LENGTH - primary_bits)
}

/// Returns the code that follows `code` in the canonical order. Both have their first bit in
/// bit 0.
fn next_code(code: usize, length: usize) -> usize {
    let zero_bits = !code & ((1 << length) - 1);
    match zero_bits.checked_ilog2() {
        Some(bit) => (code & ((1 << bit) - 1)) | 1 << bit,
        None => 0,
    }
}

/// Adds the number of code bits to the entry of a symbol.
const fn with_code_bits(symbol: u32, bits: usize) -> u32 {
    symbol + (bits as u32) * (1 << CODE_BITS_SHIFT | 1)
}

/// Returns the number of bits that `entry` consumes.
#[inline(always)]
pub(crate) const fn consumed_bits(entry: u32) -> u32 {
    entry & 63
}

/// Returns the number of code bits of `entry`, or the index bits of a subtable.
#[inline(always)]
const fn code_bits(entry: u32) -> u32 {
    (entry >> CODE_BITS_SHIFT) & 15
}

/// Returns the lowest `count` bits.
#[inline(always)]
const fn low_bits(bits: u64, count: u32) -> u64 {
    bits & ((1 << count) - 1)
}

/// Returns the length or distance of `entry`. `bits` starts with the code of the symbol.
#[inline(always)]
pub(crate) const fn value_with_extra_bits(entry: u32, bits: u64) -> usize {
    let extra_bits = low_bits(bits, consumed_bits(entry)) >> code_bits(entry);
    (entry >> VALUE_SHIFT) as usize + extra_bits as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::{
        DISTANCE_PRIMARY_BITS, DISTANCE_TABLE_SIZE, LITERAL_LENGTH_PRIMARY_BITS,
        LITERAL_LENGTH_TABLE_SIZE,
    };

    /// Table with short primary bits, to reach subtables with small codes.
    type SmallTable = DecodeTable<3, 64>;

    /// Decodes one symbol and returns its value and its number of code bits.
    fn look_up<const PRIMARY_BITS: usize, const SIZE: usize>(
        table: &DecodeTable<PRIMARY_BITS, SIZE>,
        bits: u64,
    ) -> (u32, u32) {
        let entry = table.primary_entry(bits);
        if entry & SUBTABLE != 0 {
            let primary_bits = consumed_bits(entry);
            let entry = table.subtable_entry(entry, bits >> primary_bits);
            return (entry >> VALUE_SHIFT, primary_bits + consumed_bits(entry));
        }
        (entry >> VALUE_SHIFT, consumed_bits(entry))
    }

    /// Builds a table of the code with `counts[n]` symbols of the length `n + 1`, checks every
    /// code and returns the number of used entries.
    fn used_entries<const PRIMARY_BITS: usize, const SIZE: usize>(
        counts: [usize; MAXIMUM_CODE_LENGTH],
    ) -> usize {
        let code_lengths: Vec<u8> = (1..)
            .zip(counts)
            .flat_map(|(length, count)| vec![length; count])
            .collect();
        let symbols: Vec<u32> = (0..code_lengths.len() as u32)
            .map(|symbol| symbol << VALUE_SHIFT)
            .collect();
        let mut table = DecodeTable::<PRIMARY_BITS, SIZE>::new();
        table
            .build(&code_lengths, &symbols, IncompleteCode::Rejected)
            .unwrap();

        let mut seen = vec![0; code_lengths.len()];
        for bits in 0..1 << MAXIMUM_CODE_LENGTH {
            let (symbol, length) = look_up(&table, bits);
            assert_eq!(length, u32::from(code_lengths[symbol as usize]));
            seen[symbol as usize] += 1;
        }
        for (count, length) in seen.iter().zip(code_lengths) {
            assert_eq!(*count, 1 << (MAXIMUM_CODE_LENGTH - usize::from(length)));
        }

        (0..1 << PRIMARY_BITS)
            .map(|bits| table.primary_entry(bits))
            .filter(|entry| entry & SUBTABLE != 0)
            .map(|entry| (entry >> VALUE_SHIFT) as usize + (1 << code_bits(entry)))
            .max()
            .unwrap()
    }

    #[test]
    fn largest_tables_fit() {
        let literal_length_counts = [0, 3, 1, 1, 0, 0, 0, 0, 0, 0, 0, 231, 49, 1, 2];
        assert_eq!(
            used_entries::<LITERAL_LENGTH_PRIMARY_BITS, LITERAL_LENGTH_TABLE_SIZE>(
                literal_length_counts
            ),
            2342
        );
        let distance_counts = [0, 3, 1, 1, 1, 0, 0, 0, 11, 9, 1, 1, 1, 1, 2];
        assert_eq!(
            used_entries::<DISTANCE_PRIMARY_BITS, DISTANCE_TABLE_SIZE>(distance_counts),
            402
        );
    }

    #[test]
    fn canonical_code_of_the_specification() {
        // The example of RFC 1951, section 3.2.2, with the symbols A to H.
        let lengths = [3, 3, 3, 3, 3, 2, 4, 4];
        let codes = ["010", "011", "100", "101", "110", "00", "1110", "1111"];
        let mut table = SmallTable::new();
        table
            .build(&lengths, &CODE_LENGTH_SYMBOLS, IncompleteCode::Rejected)
            .unwrap();
        for (symbol, code) in codes.iter().enumerate() {
            let bits = code
                .bytes()
                .rev()
                .fold(0, |bits, digit| bits << 1 | u64::from(digit - b'0'));
            for next_bits in 0..16 {
                assert_eq!(
                    look_up(&table, bits | next_bits << code.len()),
                    (symbol as u32, code.len() as u32),
                    "code {code}"
                );
            }
        }
    }

    #[test]
    fn subtables_of_different_sizes() {
        let lengths = [2, 2, 3, 4, 4, 4, 4, 5, 5, 5, 6, 6];
        let mut table = SmallTable::new();
        table
            .build(&lengths, &CODE_LENGTH_SYMBOLS, IncompleteCode::Rejected)
            .unwrap();
        let mut seen = [0u32; 12];
        for bits in 0..64 {
            let (symbol, length) = look_up(&table, bits);
            assert_eq!(length, u32::from(lengths[symbol as usize]), "bits {bits}");
            seen[symbol as usize] += 1;
        }
        for (count, length) in seen.iter().zip(lengths) {
            assert_eq!(*count, 64 >> length);
        }
    }

    #[test]
    fn oversubscribed_and_incomplete_codes_are_rejected() {
        let mut table = SmallTable::new();
        let mut build = |lengths: &[u8], incomplete_code| {
            table.build(lengths, &CODE_LENGTH_SYMBOLS, incomplete_code)
        };
        let error = Err(DecodeError::InvalidCodeLengths);
        for rule in [IncompleteCode::Rejected, IncompleteCode::AtMostOneCode] {
            assert_eq!(build(&[1, 1, 1], rule), error);
            assert_eq!(build(&[1, 2], rule), error);
            assert_eq!(build(&[2], rule), error);
            assert_eq!(build(&[1, 1], rule), Ok(()));
        }
        assert_eq!(build(&[0, 0], IncompleteCode::Rejected), error);
        assert_eq!(build(&[0, 1], IncompleteCode::Rejected), error);
        assert_eq!(build(&[0, 0], IncompleteCode::AtMostOneCode), Ok(()));
        assert_eq!(build(&[0, 1], IncompleteCode::AtMostOneCode), Ok(()));
    }

    #[test]
    fn single_code_leaves_the_other_bit_invalid() {
        let mut table = SmallTable::new();
        table
            .build(
                &[0, 0, 1],
                &CODE_LENGTH_SYMBOLS,
                IncompleteCode::AtMostOneCode,
            )
            .unwrap();
        for bits in 0..8 {
            let entry = table.primary_entry(bits);
            assert_eq!(consumed_bits(entry), 1);
            assert_eq!(entry & INVALID != 0, bits & 1 != 0);
        }
    }
}
