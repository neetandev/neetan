//! Division of a token sequence into blocks with similar statistics.
//!
//! The sequence starts as cells with equal token counts. The splitter joins neighbors while the
//! estimated size falls. The estimate uses the entropy of the symbols and needs no codes.

use alloc::vec::Vec;
use core::ops::Range;

use crate::{
    block::Coding,
    symbols::{SymbolCounts, Token},
};

/// Smallest number of tokens of a cell.
const MINIMUM_CELL_TOKENS: usize = 256;

/// Largest number of cells of a sequence.
const MAXIMUM_CELL_COUNT: usize = 16;

/// Number of fraction bits of an estimated size.
const FRACTION_BITS: u32 = 8;

/// Estimated size of a block header without the code lengths of the used symbols.
const HEADER_ESTIMATE: u64 = 120 << FRACTION_BITS;

/// Estimated size of the code length of a used symbol.
const CODE_LENGTH_ESTIMATE: u64 = 4 << FRACTION_BITS;

/// Number of index bits of the logarithm table.
const LOGARITHM_INDEX_BITS: u32 = 10;

/// Binary logarithms with [`FRACTION_BITS`] fraction bits. The entry 0 is unused.
static LOGARITHMS: [u16; 1 << LOGARITHM_INDEX_BITS] = compute_logarithms();

/// Computes the logarithm table.
const fn compute_logarithms() -> [u16; 1 << LOGARITHM_INDEX_BITS] {
    let mut logarithms = [0; 1 << LOGARITHM_INDEX_BITS];
    let mut value = 1;
    while value < logarithms.len() {
        // Each square of the mantissa gives one more bit of the logarithm.
        let mut logarithm = value.ilog2();
        let mut mantissa = (value as u64) << (31 - logarithm);
        let mut bit = 0;
        while bit < FRACTION_BITS {
            mantissa = (mantissa * mantissa) >> 31;
            let carry = (mantissa >> 32) as u32;
            mantissa >>= carry;
            logarithm = logarithm << 1 | carry;
            bit += 1;
        }
        logarithms[value] = logarithm as u16;
        value += 1;
    }
    logarithms
}

/// Consecutive tokens with their own codes.
pub(crate) struct Block {
    /// Bytes of the block.
    pub(crate) data: Range<usize>,
    /// Tokens of the block.
    pub(crate) tokens: Range<usize>,
    /// Smallest coding of the tokens.
    pub(crate) coding: Coding,
}

impl Block {
    /// Creates a stored block with a size of `bits`. It has no tokens.
    pub(crate) fn new_stored(data: Range<usize>, bits: u64) -> Self {
        Self {
            data,
            tokens: 0..0,
            coding: Coding::new_stored(bits),
        }
    }
}

/// Consecutive tokens that end in one block.
struct Cell {
    /// End of the bytes of the cell.
    data_end: usize,
    /// End of the tokens of the cell.
    token_end: usize,
    /// Symbol counts of the tokens.
    counts: SymbolCounts,
    /// Estimated size as a block.
    size: u64,
    /// Estimated size of a block with this cell and the next one.
    joined_size: u64,
}

/// Divides token sequences into blocks. The buffers are reused for every sequence.
#[derive(Default)]
pub(crate) struct BlockSplitter {
    /// Present cells in order.
    cells: Vec<Cell>,
}

impl BlockSplitter {
    /// Replaces `blocks` with a division of `tokens`, which describe `data`.
    pub(crate) fn split(&mut self, data: &[u8], tokens: &[Token], blocks: &mut Vec<Block>) {
        self.create_cells(data, tokens);
        self.join_neighbors();

        blocks.clear();
        let mut data_start = 0;
        let mut token_start = 0;
        for cell in &self.cells {
            blocks.push(Block {
                data: data_start..cell.data_end,
                tokens: token_start..cell.token_end,
                coding: Coding::choose(&cell.counts, cell.data_end - data_start),
            });
            data_start = cell.data_end;
            token_start = cell.token_end;
        }
    }

    /// Fills the cells with equal token counts. An empty sequence gives one empty cell.
    fn create_cells(&mut self, data: &[u8], tokens: &[Token]) {
        self.cells.clear();
        let cell_tokens = tokens
            .len()
            .div_ceil(MAXIMUM_CELL_COUNT)
            .max(MINIMUM_CELL_TOKENS);
        let mut data_end = 0;
        let mut token_end = 0;
        while token_end < tokens.len() || self.cells.is_empty() {
            let mut counts = SymbolCounts::EMPTY;
            for token in tokens[token_end..].iter().take(cell_tokens) {
                counts.add_token(*token, data[data_end]);
                data_end += usize::from(token.length);
                token_end += 1;
            }
            self.cells.push(Cell {
                data_end,
                token_end,
                counts,
                size: 0,
                joined_size: 0,
            });
        }
    }

    /// Joins the two neighbors with the largest gain until no join gives a gain.
    fn join_neighbors(&mut self) {
        if self.cells.len() < 2 {
            return;
        }
        for cell in &mut self.cells {
            cell.size = estimate_size(&cell.counts, &SymbolCounts::EMPTY);
        }
        for index in 0..self.cells.len() - 1 {
            self.update_joined_size(index);
        }
        loop {
            let best = self
                .cells
                .windows(2)
                .enumerate()
                .filter_map(|(index, pair)| {
                    let gain = (pair[0].size + pair[1].size).checked_sub(pair[0].joined_size)?;
                    Some((gain, index))
                })
                .max_by_key(|&(gain, _)| gain);
            let Some((_, index)) = best else {
                return;
            };
            let next = self.cells.remove(index + 1);
            let cell = &mut self.cells[index];
            cell.data_end = next.data_end;
            cell.token_end = next.token_end;
            cell.counts.add(&next.counts);
            cell.size = cell.joined_size;
            if index + 1 < self.cells.len() {
                self.update_joined_size(index);
            }
            if index > 0 {
                self.update_joined_size(index - 1);
            }
        }
    }

    /// Estimates the size of a block with the cell at `index` and the next one.
    fn update_joined_size(&mut self, index: usize) {
        self.cells[index].joined_size =
            estimate_size(&self.cells[index].counts, &self.cells[index + 1].counts);
    }
}

/// Estimates the size of a block with the symbols of two counts. The result leaves out the extra
/// bits, which are the same for every division.
fn estimate_size(first: &SymbolCounts, second: &SymbolCounts) -> u64 {
    HEADER_ESTIMATE
        + estimate_code_size(&first.literal_length, &second.literal_length)
        + estimate_code_size(&first.distance, &second.distance)
}

/// Estimates the size of the symbols of one alphabet with their code lengths.
fn estimate_code_size(first: &[u32], second: &[u32]) -> u64 {
    let mut total = 0;
    let mut weights = 0;
    let mut used_symbols = 0;
    for (first, second) in first.iter().zip(second) {
        let count = first + second;
        total += count;
        weights += weight(count);
        used_symbols += u64::from(count != 0);
    }
    weight(total).saturating_sub(weights) + used_symbols * CODE_LENGTH_ESTIMATE
}

/// Returns `count` multiplied by its binary logarithm with [`FRACTION_BITS`] fraction bits.
#[inline(always)]
fn weight(count: u32) -> u64 {
    let shift = (u32::BITS - count.leading_zeros()).saturating_sub(LOGARITHM_INDEX_BITS);
    let logarithm = u32::from(LOGARITHMS[(count >> shift) as usize]) + (shift << FRACTION_BITS);
    u64::from(count) * u64::from(logarithm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_data::Random;

    /// Splits literals and checks that the blocks cover them. Returns the ends of the blocks.
    fn split_literals(splitter: &mut BlockSplitter, data: &[u8]) -> Vec<usize> {
        let mut blocks = Vec::new();
        splitter.split(data, &vec![Token::LITERAL; data.len()], &mut blocks);
        let mut end = 0;
        for block in &blocks {
            assert_eq!(block.data, block.tokens);
            assert_eq!(block.data.start, end);
            end = block.data.end;
            let mut counts = SymbolCounts::EMPTY;
            for &byte in &data[block.data.clone()] {
                counts.add_token(Token::LITERAL, byte);
            }
            let coding = Coding::choose(&counts, block.data.len());
            assert_eq!(coding.bits, block.coding.bits);
        }
        assert_eq!(end, data.len());
        blocks.iter().map(|block| block.data.end).collect()
    }

    #[test]
    fn changed_statistics_start_a_block() {
        let mut random = Random::new(6);
        let mut splitter = BlockSplitter::default();
        let letters: Vec<u8> = random.bytes(8192, 8).iter().map(|byte| byte + 97).collect();
        let digits: Vec<u8> = random.bytes(8192, 8).iter().map(|byte| byte + 48).collect();
        assert_eq!(
            split_literals(&mut splitter, &[letters.as_slice(), &digits].concat()),
            [8192, 16384]
        );
        assert_eq!(
            split_literals(
                &mut splitter,
                &[letters.as_slice(), &digits, &letters, &digits].concat()
            ),
            [8192, 16384, 24576, 32768]
        );
    }

    #[test]
    fn equal_statistics_stay_one_block() {
        let mut random = Random::new(7);
        let mut splitter = BlockSplitter::default();
        for length in [0, 1, 255, 256, 257, 768, 18816, 70000] {
            for alphabet in [1, 8, 256] {
                let data = random.bytes(length, alphabet);
                assert_eq!(split_literals(&mut splitter, &data), [length]);
            }
        }
    }

    #[test]
    fn weights_are_close_to_the_exact_values() {
        assert_eq!(weight(0), 0);
        for count in (1..5000).chain([65535, 65536, 262_141, 1_000_000]) {
            let exact = f64::from(count) * f64::from(count).log2() * 256.0;
            let difference = (exact - weight(count) as f64).abs();
            assert!(difference <= f64::from(count) * 2.0, "count {count}");
        }
    }

    #[test]
    fn estimate_is_close_to_the_real_size() {
        let mut random = Random::new(8);
        for alphabet in [30, 100, 256] {
            let mut counts = SymbolCounts::EMPTY;
            for _ in 0..3000 {
                let symbol = random.below(alphabet).min(random.below(alphabet));
                counts.add_token(Token::LITERAL, symbol as u8);
            }
            let estimate = estimate_size(&counts, &SymbolCounts::EMPTY) >> FRACTION_BITS;
            let real = Coding::choose(&counts, 3000).bits;
            assert!(estimate.abs_diff(real) < real / 20);
        }
    }
}
