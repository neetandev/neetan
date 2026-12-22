//! Coding of a block: its type, its size and its bits.

use crate::{
    bit_writer::BitWriter,
    dynamic_header::DynamicHeader,
    format::{
        BLOCK_TYPE_DYNAMIC, BLOCK_TYPE_FIXED, BLOCK_TYPE_STORED, DISTANCE_BASE,
        DISTANCE_EXTRA_BITS, DISTANCE_SYMBOL_COUNT, END_OF_BLOCK_SYMBOL, FIRST_LENGTH_SYMBOL,
        FIXED_DISTANCE_CODE_LENGTHS, FIXED_LITERAL_LENGTH_CODE_LENGTHS, LENGTH_BASE,
        LENGTH_EXTRA_BITS, LITERAL_LENGTH_SYMBOL_COUNT, MAXIMUM_DECLARED_LITERAL_LENGTH_CODES,
        MAXIMUM_STORED_LENGTH, distance_symbol, length_index,
    },
    huffman::assign_codes,
    symbols::{CodeLengths, SymbolCounts, Token, USED_DISTANCE_CODES},
};

/// Number of bits of the final flag and the block type.
const BLOCK_START_BITS: u32 = 3;

/// Number of bits of the length of a stored block and its complement.
const STORED_LENGTH_BITS: u32 = 32;

/// Number of bytes of a stored block besides its data. The first byte holds the block start.
pub(crate) const STORED_BLOCK_OVERHEAD: usize = 1 + STORED_LENGTH_BITS as usize / 8;

/// Bit position with the largest stored block. The block start reaches one bit into a second byte.
const LARGEST_STORED_BIT_POSITION: u64 = 6;

/// Code lengths of the fixed codes without the reserved symbols.
const FIXED_CODE_LENGTHS: CodeLengths = {
    let mut code_lengths = CodeLengths {
        literal_length: [0; MAXIMUM_DECLARED_LITERAL_LENGTH_CODES],
        distance: [0; USED_DISTANCE_CODES],
    };
    let mut symbol = 0;
    while symbol < MAXIMUM_DECLARED_LITERAL_LENGTH_CODES {
        code_lengths.literal_length[symbol] = FIXED_LITERAL_LENGTH_CODE_LENGTHS[symbol];
        symbol += 1;
    }
    symbol = 0;
    while symbol < USED_DISTANCE_CODES {
        code_lengths.distance[symbol] = FIXED_DISTANCE_CODE_LENGTHS[symbol];
        symbol += 1;
    }
    code_lengths
};

/// Type of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockKind {
    /// The bytes as they are, in as many blocks as the length needs.
    Stored,
    /// Tokens with the fixed codes.
    Fixed,
    /// Tokens with own codes.
    Dynamic,
}

/// Smallest coding of a block.
#[derive(Clone, Copy)]
pub(crate) struct Coding {
    /// Type of the block.
    pub(crate) kind: BlockKind,
    /// Codes of a dynamic block. Other blocks ignore them.
    code_lengths: CodeLengths,
    /// Number of bits of the block with its start and its end symbol.
    pub(crate) bits: u64,
}

impl Coding {
    /// Creates the coding of a stored block with a size of `bits`.
    pub(crate) fn new_stored(bits: u64) -> Self {
        Self {
            kind: BlockKind::Stored,
            code_lengths: FIXED_CODE_LENGTHS,
            bits,
        }
    }

    /// Chooses the smallest coding of `length` bytes with these symbol counts.
    ///
    /// The size of a stored block depends on its bit position. The choice uses the largest size.
    pub(crate) fn choose(counts: &SymbolCounts, length: usize) -> Self {
        let code_lengths = counts.code_lengths();
        let start_bits = u64::from(BLOCK_START_BITS);
        let mut coding = Self {
            kind: BlockKind::Dynamic,
            code_lengths,
            bits: start_bits
                + u64::from(DynamicHeader::new(&code_lengths).bits())
                + counts.data_bits(&code_lengths),
        };
        let fixed_bits = start_bits + counts.data_bits(&FIXED_CODE_LENGTHS);
        if fixed_bits <= coding.bits {
            coding.kind = BlockKind::Fixed;
            coding.bits = fixed_bits;
        }
        coding.store_if_smaller(stored_block_bits(LARGEST_STORED_BIT_POSITION, length));
        coding
    }

    /// Changes to a stored block of the size `stored_bits` when it is not larger.
    pub(crate) fn store_if_smaller(&mut self, stored_bits: u64) {
        if stored_bits <= self.bits {
            self.kind = BlockKind::Stored;
            self.bits = stored_bits;
        }
    }

    /// Writes a block. `tokens` describe the bytes `data`.
    pub(crate) fn write(
        &self,
        writer: &mut BitWriter,
        data: &[u8],
        tokens: &[Token],
        is_final: bool,
    ) {
        match self.kind {
            BlockKind::Stored => write_stored_blocks(writer, data, is_final),
            BlockKind::Fixed => {
                write_block_start(writer, BLOCK_TYPE_FIXED, is_final);
                write_tokens(
                    writer,
                    data,
                    tokens,
                    &FIXED_LITERAL_LENGTH_CODE_LENGTHS,
                    &FIXED_DISTANCE_CODE_LENGTHS,
                );
            }
            BlockKind::Dynamic => {
                write_block_start(writer, BLOCK_TYPE_DYNAMIC, is_final);
                DynamicHeader::new(&self.code_lengths).write(writer);
                write_tokens(
                    writer,
                    data,
                    tokens,
                    &self.code_lengths.literal_length,
                    &self.code_lengths.distance,
                );
            }
        }
    }
}

/// Returns the number of bits of stored blocks for `length` bytes at a bit position.
pub(crate) fn stored_block_bits(bit_position: u64, length: usize) -> u64 {
    let data_position = (bit_position + u64::from(BLOCK_START_BITS)).next_multiple_of(8)
        + u64::from(STORED_LENGTH_BITS);
    let more_blocks = length.div_ceil(MAXIMUM_STORED_LENGTH).saturating_sub(1);
    data_position - bit_position + 8 * (length + more_blocks * STORED_BLOCK_OVERHEAD) as u64
}

/// Writes the final flag and the type of a block.
fn write_block_start(writer: &mut BitWriter, block_type: u32, is_final: bool) {
    writer.write(u32::from(is_final) | block_type << 1, BLOCK_START_BITS);
}

/// Writes `data` as stored blocks.
fn write_stored_blocks(writer: &mut BitWriter, data: &[u8], is_final: bool) {
    let mut parts = data.chunks(MAXIMUM_STORED_LENGTH).peekable();
    while let Some(part) = parts.next() {
        write_block_start(
            writer,
            BLOCK_TYPE_STORED,
            is_final && parts.peek().is_none(),
        );
        writer.align_to_byte();
        let length = part.len() as u16;
        writer.write(
            u32::from(length) | u32::from(!length) << 16,
            STORED_LENGTH_BITS,
        );
        writer.write_bytes(part);
    }
}

/// Writes the tokens of a block and the end of block symbol.
fn write_tokens(
    writer: &mut BitWriter,
    data: &[u8],
    tokens: &[Token],
    literal_length_code_lengths: &[u8],
    distance_code_lengths: &[u8],
) {
    let mut literal_length_codes = [0u16; LITERAL_LENGTH_SYMBOL_COUNT];
    let mut distance_codes = [0u16; DISTANCE_SYMBOL_COUNT];
    assign_codes(literal_length_code_lengths, &mut literal_length_codes);
    assign_codes(distance_code_lengths, &mut distance_codes);

    let write_literal_length = |writer: &mut BitWriter, symbol: usize| {
        writer.write(
            u32::from(literal_length_codes[symbol]),
            u32::from(literal_length_code_lengths[symbol]),
        );
    };
    let mut position = 0;
    for token in tokens {
        if token.distance == 0 {
            write_literal_length(writer, usize::from(data[position]));
        } else {
            let index = length_index(usize::from(token.length));
            write_literal_length(writer, FIRST_LENGTH_SYMBOL + index);
            writer.write(
                u32::from(token.length - LENGTH_BASE[index]),
                u32::from(LENGTH_EXTRA_BITS[index]),
            );
            let symbol = distance_symbol(usize::from(token.distance));
            writer.write(
                u32::from(distance_codes[symbol]),
                u32::from(distance_code_lengths[symbol]),
            );
            writer.write(
                u32::from(token.distance - DISTANCE_BASE[symbol]),
                u32::from(DISTANCE_EXTRA_BITS[symbol]),
            );
        }
        position += usize::from(token.length);
    }
    debug_assert_eq!(position, data.len());
    write_literal_length(writer, END_OF_BLOCK_SYMBOL);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decoder::Decoder, test_data::Random};

    /// Writes literals as one block after `skipped` bits and returns the kind.
    fn write_literals(data: &[u8], skipped: u32) -> BlockKind {
        let tokens = vec![Token::LITERAL; data.len()];
        let mut counts = SymbolCounts::EMPTY;
        for &byte in data {
            counts.add_token(Token::LITERAL, byte);
        }
        let mut coding = Coding::choose(&counts, data.len());
        let mut output = vec![0; data.len() + 100];
        let mut writer = BitWriter::new(&mut output);
        // Empty fixed blocks have ten bits.
        for _ in 0..skipped {
            write_block_start(&mut writer, BLOCK_TYPE_FIXED, false);
            writer.write(0, 7);
        }
        let start = writer.bit_position();
        coding.store_if_smaller(stored_block_bits(start, data.len()));
        coding.write(&mut writer, data, &tokens, true);
        assert_eq!(writer.bit_position(), start + coding.bits);
        let length = writer.finish();

        let mut decoded = vec![0; data.len()];
        let lengths = Decoder::new().decode(&output, &mut decoded).unwrap();
        assert_eq!(lengths.consumed, length);
        assert_eq!(lengths.produced, data.len());
        assert_eq!(decoded, data);
        coding.kind
    }

    #[test]
    fn smallest_kind_wins() {
        let mut random = Random::new(2);
        let noise = random.bytes(70000, 256);
        let digits = random.bytes(3000, 10);
        for skipped in 0..8 {
            assert_eq!(write_literals(&[], skipped), BlockKind::Fixed);
            assert_eq!(write_literals(b"abc", skipped), BlockKind::Fixed);
            assert_eq!(write_literals(&[200; 40], skipped), BlockKind::Dynamic);
            assert_eq!(write_literals(&digits, skipped), BlockKind::Dynamic);
            assert_eq!(write_literals(&noise[..1000], skipped), BlockKind::Stored);
            assert_eq!(write_literals(&noise, skipped), BlockKind::Stored);
        }
    }

    #[test]
    fn stored_size_depends_on_the_bit_position() {
        let sizes: Vec<u64> = (0..9)
            .map(|position| stored_block_bits(position, 1))
            .collect();
        assert_eq!(sizes, [48, 47, 46, 45, 44, 43, 50, 49, 48]);
        assert_eq!(sizes.iter().max(), Some(&sizes[6]));
        assert_eq!(stored_block_bits(0, 65535), 8 * (5 + 65535));
        assert_eq!(stored_block_bits(0, 65536), 8 * (10 + 65536));
    }
}
