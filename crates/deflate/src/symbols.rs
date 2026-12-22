//! Symbols of a block with their counts and code lengths.

use crate::{
    format::{
        DISTANCE_BASE, DISTANCE_EXTRA_BITS, END_OF_BLOCK_SYMBOL, FIRST_LENGTH_SYMBOL,
        LENGTH_EXTRA_BITS, MAXIMUM_CODE_LENGTH, MAXIMUM_DECLARED_LITERAL_LENGTH_CODES,
        distance_symbol, length_index,
    },
    huffman::compute_code_lengths,
};

/// Number of distance codes that a stream can use.
pub(crate) const USED_DISTANCE_CODES: usize = DISTANCE_BASE.len();

/// Code lengths of the literal/length and the distance code of a block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct CodeLengths {
    /// Code lengths of the literal/length alphabet.
    pub(crate) literal_length: [u8; MAXIMUM_DECLARED_LITERAL_LENGTH_CODES],
    /// Code lengths of the distance alphabet.
    pub(crate) distance: [u8; USED_DISTANCE_CODES],
}

/// Literal or match of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token {
    /// Length of the match, or 1 for a literal.
    pub(crate) length: u16,
    /// Distance of the match, or 0 for a literal.
    pub(crate) distance: u16,
}

impl Token {
    /// A literal.
    pub(crate) const LITERAL: Self = Self {
        length: 1,
        distance: 0,
    };
}

/// Number of uses of the symbols of a block.
pub(crate) struct SymbolCounts {
    /// Counts of the literal/length alphabet.
    pub(crate) literal_length: [u32; MAXIMUM_DECLARED_LITERAL_LENGTH_CODES],
    /// Counts of the distance alphabet.
    pub(crate) distance: [u32; USED_DISTANCE_CODES],
}

impl SymbolCounts {
    /// Counts of a block without data. It holds the end of block symbol.
    pub(crate) const EMPTY: Self = {
        let mut literal_length = [0; MAXIMUM_DECLARED_LITERAL_LENGTH_CODES];
        literal_length[END_OF_BLOCK_SYMBOL] = 1;
        Self {
            literal_length,
            distance: [0; USED_DISTANCE_CODES],
        }
    };

    /// Adds a token. `literal` is the byte of a literal.
    #[inline(always)]
    pub(crate) fn add_token(&mut self, token: Token, literal: u8) {
        if token.distance == 0 {
            self.literal_length[usize::from(literal)] += 1;
        } else {
            let index = length_index(usize::from(token.length));
            self.literal_length[FIRST_LENGTH_SYMBOL + index] += 1;
            self.distance[distance_symbol(usize::from(token.distance))] += 1;
        }
    }

    /// Adds the counts of the block that follows. Both blocks share one end of block symbol.
    pub(crate) fn add(&mut self, next: &Self) {
        for (count, next) in self.literal_length.iter_mut().zip(&next.literal_length) {
            *count += next;
        }
        for (count, next) in self.distance.iter_mut().zip(&next.distance) {
            *count += next;
        }
        self.literal_length[END_OF_BLOCK_SYMBOL] = 1;
    }

    /// Returns the optimal code lengths of the counts.
    pub(crate) fn code_lengths(&self) -> CodeLengths {
        let mut code_lengths = CodeLengths {
            literal_length: [0; MAXIMUM_DECLARED_LITERAL_LENGTH_CODES],
            distance: [0; USED_DISTANCE_CODES],
        };
        compute_code_lengths(
            &self.literal_length,
            MAXIMUM_CODE_LENGTH,
            &mut code_lengths.literal_length,
        );
        compute_code_lengths(
            &self.distance,
            MAXIMUM_CODE_LENGTH,
            &mut code_lengths.distance,
        );
        code_lengths
    }

    /// Returns the number of bits of the symbols with their extra bits.
    pub(crate) fn data_bits(&self, code_lengths: &CodeLengths) -> u64 {
        let code_bits = |counts: &[u32], code_lengths: &[u8]| -> u64 {
            counts
                .iter()
                .zip(code_lengths)
                .map(|(&count, &length)| u64::from(count) * u64::from(length))
                .sum()
        };
        code_bits(&self.literal_length, &code_lengths.literal_length)
            + code_bits(
                &self.literal_length[FIRST_LENGTH_SYMBOL..],
                &LENGTH_EXTRA_BITS,
            )
            + code_bits(&self.distance, &code_lengths.distance)
            + code_bits(&self.distance, &DISTANCE_EXTRA_BITS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_count_their_symbols() {
        let mut counts = SymbolCounts::EMPTY;
        counts.add_token(Token::LITERAL, 7);
        counts.add_token(Token::LITERAL, 7);
        for (length, distance) in [(3, 1), (258, 32768), (257, 24577)] {
            counts.add_token(Token { length, distance }, 7);
        }
        let mut expected = SymbolCounts::EMPTY;
        expected.literal_length[7] = 2;
        expected.literal_length[257] = 1;
        expected.literal_length[284] = 1;
        expected.literal_length[285] = 1;
        expected.distance[0] = 1;
        expected.distance[29] = 2;
        assert_eq!(counts.literal_length, expected.literal_length);
        assert_eq!(counts.distance, expected.distance);

        // Two literals, four symbols of the first code, three distances and the extra bits.
        let code_lengths = CodeLengths {
            literal_length: [9; MAXIMUM_DECLARED_LITERAL_LENGTH_CODES],
            distance: [5; USED_DISTANCE_CODES],
        };
        assert_eq!(counts.data_bits(&code_lengths), 6 * 9 + 3 * 5 + 5 + 2 * 13);

        expected.add(&counts);
        assert_eq!(expected.literal_length[END_OF_BLOCK_SYMBOL], 1);
        assert_eq!(expected.literal_length[7], 4);
        assert_eq!(expected.distance[29], 4);
    }
}
