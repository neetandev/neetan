//! Decoder of raw Deflate streams.

use core::fmt;

use crate::{
    bit_reader::{BitReader, REFILL_BYTES, REFILLED_BITS},
    decode_table::{
        CODE_LENGTH_SYMBOLS, DISTANCE_SYMBOLS, DecodeTable, END_OF_BLOCK, INVALID, IncompleteCode,
        LITERAL, LITERAL_LENGTH_SYMBOLS, SUBTABLE, VALUE_SHIFT, consumed_bits,
        value_with_extra_bits,
    },
    format::{
        BLOCK_TYPE_DYNAMIC, BLOCK_TYPE_FIXED, BLOCK_TYPE_STORED, CODE_LENGTH_ORDER,
        CODE_LENGTH_SYMBOL_COUNT, DISTANCE_SYMBOL_COUNT, END_OF_BLOCK_SYMBOL,
        FIXED_DISTANCE_CODE_LENGTHS, FIXED_LITERAL_LENGTH_CODE_LENGTHS,
        LITERAL_LENGTH_SYMBOL_COUNT, MAXIMUM_CODE_LENGTH_CODE_LENGTH,
        MAXIMUM_DECLARED_LITERAL_LENGTH_CODES,
    },
};

/// Number of index bits of the primary literal/length table.
pub(crate) const LITERAL_LENGTH_PRIMARY_BITS: usize = 11;

/// Size of the literal/length table. The largest table of 288 symbols has 2342 entries.
pub(crate) const LITERAL_LENGTH_TABLE_SIZE: usize = 4096;

/// Number of index bits of the primary distance table.
pub(crate) const DISTANCE_PRIMARY_BITS: usize = 8;

/// Size of the distance table. The largest table of 32 symbols has 402 entries.
pub(crate) const DISTANCE_TABLE_SIZE: usize = 512;

/// Size of the table of the code length code, which has no subtables.
const CODE_LENGTH_TABLE_SIZE: usize = 1 << MAXIMUM_CODE_LENGTH_CODE_LENGTH;

/// Largest number of literals that the fast loop decodes after one refill. The remaining bits
/// hold one length symbol with its extra bits.
const LITERALS_PER_REFILL: usize = 3;

/// Largest number of bits of a length symbol with its extra bits.
const MAXIMUM_LENGTH_BITS: usize = 20;

/// Largest number of bits of a distance symbol with its extra bits.
const MAXIMUM_DISTANCE_BITS: u32 = 28;

const _: () = assert!(
    LITERALS_PER_REFILL * LITERAL_LENGTH_PRIMARY_BITS + MAXIMUM_LENGTH_BITS
        <= REFILLED_BITS as usize
);

/// Number of bytes that a match copy can write behind the end of the match.
const COPY_MARGIN: usize = 2 * COPY_CHUNK;

/// Number of bytes that a match copy transfers in one step.
const COPY_CHUNK: usize = 16;

/// Cause of a failed decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ends before the end of the stream.
    TruncatedInput,
    /// The stream holds more data than the output slice takes.
    OutputTooSmall,
    /// A block has the reserved block type 3.
    ReservedBlockType,
    /// The length of a stored block does not match its complement.
    StoredLengthMismatch,
    /// The code lengths of a dynamic block do not describe a valid code.
    InvalidCodeLengths,
    /// The input holds an unused code or a reserved symbol.
    InvalidSymbol,
    /// A match starts before the start of the output.
    DistanceTooFar,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TruncatedInput => "the deflate stream is truncated",
            Self::OutputTooSmall => "the deflate stream is larger than the output",
            Self::ReservedBlockType => "a deflate block has the reserved block type",
            Self::StoredLengthMismatch => "a stored deflate block has a wrong length check",
            Self::InvalidCodeLengths => "a deflate block has invalid code lengths",
            Self::InvalidSymbol => "a deflate block holds an invalid symbol",
            Self::DistanceTooFar => "a deflate match starts before the start of the output",
        })
    }
}

impl core::error::Error for DecodeError {}

/// Lengths of a decoded stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedLengths {
    /// Number of input bytes of the stream. The last byte counts when the stream uses a part of it.
    pub consumed: usize,
    /// Number of bytes written to the output.
    pub produced: usize,
}

/// Decoder of raw Deflate streams. It holds the code tables and is reusable for any number of
/// independent streams.
pub struct Decoder {
    /// Table of the literal/length code of the present block.
    literal_length_table: DecodeTable<LITERAL_LENGTH_PRIMARY_BITS, LITERAL_LENGTH_TABLE_SIZE>,
    /// Table of the distance code of the present block.
    distance_table: DecodeTable<DISTANCE_PRIMARY_BITS, DISTANCE_TABLE_SIZE>,
    /// True when both tables hold the fixed codes.
    holds_fixed_codes: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// Creates a decoder.
    pub const fn new() -> Self {
        Self {
            literal_length_table: DecodeTable::new(),
            distance_table: DecodeTable::new(),
            holds_fixed_codes: false,
        }
    }

    /// Decodes the stream at the start of `input` into the start of `output`.
    ///
    /// `input` can hold more bytes after the stream and `output` can be larger than the data.
    /// The bytes of `output` after the produced length are unspecified. After an error all of its
    /// contents are unspecified.
    pub fn decode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<DecodedLengths, DecodeError> {
        let mut reader = BitReader::new(input);
        let mut produced = 0;
        loop {
            let is_final = reader.read(1)? != 0;
            match reader.read(2)? {
                BLOCK_TYPE_STORED => produced = copy_stored_block(&mut reader, output, produced)?,
                BLOCK_TYPE_FIXED => {
                    self.load_fixed_codes()?;
                    produced = self.decode_block(&mut reader, output, produced)?;
                }
                BLOCK_TYPE_DYNAMIC => {
                    self.read_dynamic_codes(&mut reader)?;
                    produced = self.decode_block(&mut reader, output, produced)?;
                }
                _ => return Err(DecodeError::ReservedBlockType),
            }
            if is_final {
                return Ok(DecodedLengths {
                    consumed: reader.consumed_bytes(),
                    produced,
                });
            }
        }
    }

    /// Fills the tables with the fixed codes.
    fn load_fixed_codes(&mut self) -> Result<(), DecodeError> {
        if !self.holds_fixed_codes {
            self.literal_length_table.build(
                &FIXED_LITERAL_LENGTH_CODE_LENGTHS,
                &LITERAL_LENGTH_SYMBOLS,
                IncompleteCode::Rejected,
            )?;
            self.distance_table.build(
                &FIXED_DISTANCE_CODE_LENGTHS,
                &DISTANCE_SYMBOLS,
                IncompleteCode::Rejected,
            )?;
            self.holds_fixed_codes = true;
        }
        Ok(())
    }

    /// Reads the header of a dynamic block and fills the tables with its codes.
    fn read_dynamic_codes(&mut self, reader: &mut BitReader) -> Result<(), DecodeError> {
        self.holds_fixed_codes = false;
        let literal_length_count = reader.read(5)? as usize + 257;
        let distance_count = reader.read(5)? as usize + 1;
        let code_length_count = reader.read(4)? as usize + 4;
        if literal_length_count > MAXIMUM_DECLARED_LITERAL_LENGTH_CODES {
            return Err(DecodeError::InvalidCodeLengths);
        }

        let mut code_length_code_lengths = [0u8; CODE_LENGTH_SYMBOL_COUNT];
        for &symbol in &CODE_LENGTH_ORDER[..code_length_count] {
            code_length_code_lengths[usize::from(symbol)] = reader.read(3)? as u8;
        }
        let mut code_length_table =
            DecodeTable::<MAXIMUM_CODE_LENGTH_CODE_LENGTH, CODE_LENGTH_TABLE_SIZE>::new();
        code_length_table.build(
            &code_length_code_lengths,
            &CODE_LENGTH_SYMBOLS,
            IncompleteCode::Rejected,
        )?;

        let mut code_lengths = [0u8; LITERAL_LENGTH_SYMBOL_COUNT + DISTANCE_SYMBOL_COUNT];
        let code_lengths = &mut code_lengths[..literal_length_count + distance_count];
        let mut index = 0;
        while index < code_lengths.len() {
            reader.refill();
            let entry = code_length_table.primary_entry(reader.buffer);
            reader.consume(consumed_bits(entry))?;
            let symbol = (entry >> VALUE_SHIFT) as u8;
            let (value, repeat) = match symbol {
                0..=15 => {
                    code_lengths[index] = symbol;
                    index += 1;
                    continue;
                }
                16 => {
                    let Some(previous) = index.checked_sub(1) else {
                        return Err(DecodeError::InvalidCodeLengths);
                    };
                    (code_lengths[previous], 3 + reader.read(2)?)
                }
                17 => (0, 3 + reader.read(3)?),
                _ => (0, 11 + reader.read(7)?),
            };
            let end = index + repeat as usize;
            code_lengths
                .get_mut(index..end)
                .ok_or(DecodeError::InvalidCodeLengths)?
                .fill(value);
            index = end;
        }

        let (literal_length_code_lengths, distance_code_lengths) =
            code_lengths.split_at(literal_length_count);
        if literal_length_code_lengths[END_OF_BLOCK_SYMBOL] == 0 {
            return Err(DecodeError::InvalidCodeLengths);
        }
        self.literal_length_table.build(
            literal_length_code_lengths,
            &LITERAL_LENGTH_SYMBOLS,
            IncompleteCode::AtMostOneCode,
        )?;
        self.distance_table.build(
            distance_code_lengths,
            &DISTANCE_SYMBOLS,
            IncompleteCode::AtMostOneCode,
        )
    }

    /// Decodes the symbols of a block up to its end. `produced` is the length of the output so
    /// far. Returns its new length.
    fn decode_block(
        &self,
        reader: &mut BitReader,
        output: &mut [u8],
        produced: usize,
    ) -> Result<usize, DecodeError> {
        let (mut produced, ended) = self.decode_fast(reader, output, produced)?;
        if ended {
            return Ok(produced);
        }

        loop {
            reader.refill();
            let mut bits = reader.buffer;
            let mut entry = self.literal_length_table.primary_entry(bits);
            if entry & SUBTABLE != 0 {
                reader.consume(consumed_bits(entry))?;
                bits = reader.buffer;
                entry = self.literal_length_table.subtable_entry(entry, bits);
            }
            reader.consume(consumed_bits(entry))?;
            if entry & LITERAL != 0 {
                *output
                    .get_mut(produced)
                    .ok_or(DecodeError::OutputTooSmall)? = (entry >> VALUE_SHIFT) as u8;
                produced += 1;
                continue;
            }
            if entry & END_OF_BLOCK != 0 {
                return Ok(produced);
            }
            if entry & INVALID != 0 {
                return Err(DecodeError::InvalidSymbol);
            }
            let length = value_with_extra_bits(entry, bits);

            reader.refill();
            bits = reader.buffer;
            entry = self.distance_table.primary_entry(bits);
            if entry & SUBTABLE != 0 {
                reader.consume(consumed_bits(entry))?;
                bits = reader.buffer;
                entry = self.distance_table.subtable_entry(entry, bits);
            }
            reader.consume(consumed_bits(entry))?;
            if entry & INVALID != 0 {
                return Err(DecodeError::InvalidSymbol);
            }
            let distance = value_with_extra_bits(entry, bits);
            copy_match(output, produced, distance, length)?;
            produced += length;
        }
    }

    /// Decodes symbols while enough input and output is left to check the limits once per step.
    /// Returns the new length of the output and true at the end of the block.
    #[inline(always)]
    fn decode_fast(
        &self,
        reader: &mut BitReader,
        output: &mut [u8],
        mut produced: usize,
    ) -> Result<(usize, bool), DecodeError> {
        let input = reader.input;
        let mut position = reader.position;
        let mut buffer = reader.buffer;
        let mut count = reader.count;
        let mut ended = false;

        // One step refills the buffer twice. The first refill reads at most 8 bytes.
        while let Some(source) = input
            .get(position..)
            .and_then(|rest| rest.first_chunk::<{ 2 * REFILL_BYTES }>())
            && let Some(literals) = output
                .get_mut(produced..)
                .and_then(|rest| rest.first_chunk_mut::<{ LITERALS_PER_REFILL + 1 }>())
        {
            buffer |= read_word(source, 0) << count;
            let mut advance = ((63 - count) >> 3) as usize;
            count |= REFILLED_BITS;

            let mut literal_count = 0;
            let mut entry = self.literal_length_table.primary_entry(buffer);
            while entry & LITERAL != 0 && literal_count < LITERALS_PER_REFILL {
                literals[literal_count] = (entry >> VALUE_SHIFT) as u8;
                literal_count += 1;
                buffer >>= consumed_bits(entry);
                count -= consumed_bits(entry);
                entry = self.literal_length_table.primary_entry(buffer);
            }
            if entry & SUBTABLE != 0 {
                buffer >>= consumed_bits(entry);
                count -= consumed_bits(entry);
                entry = self.literal_length_table.subtable_entry(entry, buffer);
            }
            let bits = buffer;
            buffer >>= consumed_bits(entry);
            count -= consumed_bits(entry);
            if entry & (LITERAL | END_OF_BLOCK | INVALID) != 0 {
                position += advance;
                if entry & LITERAL != 0 {
                    literals[literal_count] = (entry >> VALUE_SHIFT) as u8;
                    produced += literal_count + 1;
                    continue;
                }
                if entry & INVALID != 0 {
                    return Err(DecodeError::InvalidSymbol);
                }
                produced += literal_count;
                ended = true;
                break;
            }
            let length = value_with_extra_bits(entry, bits);
            produced += literal_count;

            if count < MAXIMUM_DISTANCE_BITS {
                buffer |= read_word(source, advance) << count;
                advance += ((63 - count) >> 3) as usize;
                count |= REFILLED_BITS;
            }
            position += advance;
            let mut entry = self.distance_table.primary_entry(buffer);
            if entry & (SUBTABLE | INVALID) != 0 {
                if entry & SUBTABLE != 0 {
                    buffer >>= consumed_bits(entry);
                    count -= consumed_bits(entry);
                    entry = self.distance_table.subtable_entry(entry, buffer);
                }
                if entry & INVALID != 0 {
                    return Err(DecodeError::InvalidSymbol);
                }
            }
            let distance = value_with_extra_bits(entry, buffer);
            buffer >>= consumed_bits(entry);
            count -= consumed_bits(entry);
            copy_match(output, produced, distance, length)?;
            produced += length;
        }

        reader.position = position;
        reader.buffer = buffer;
        reader.count = count;
        Ok((produced, ended))
    }
}

/// Reads the eight bytes of `source` at `offset`, which is below 8.
#[inline(always)]
fn read_word(source: &[u8; 2 * REFILL_BYTES], offset: usize) -> u64 {
    source[offset & (REFILL_BYTES - 1)..]
        .first_chunk()
        .map_or(0, |bytes| u64::from_le_bytes(*bytes))
}

/// Copies a stored block to the output and returns the new length of the output.
fn copy_stored_block(
    reader: &mut BitReader,
    output: &mut [u8],
    produced: usize,
) -> Result<usize, DecodeError> {
    reader.align_to_byte();
    let (header, data) = reader.input[reader.position..]
        .split_first_chunk::<4>()
        .ok_or(DecodeError::TruncatedInput)?;
    let length = u16::from_le_bytes([header[0], header[1]]);
    if length != !u16::from_le_bytes([header[2], header[3]]) {
        return Err(DecodeError::StoredLengthMismatch);
    }
    let length = usize::from(length);
    let source = data.get(..length).ok_or(DecodeError::TruncatedInput)?;
    output[produced..]
        .get_mut(..length)
        .ok_or(DecodeError::OutputTooSmall)?
        .copy_from_slice(source);
    reader.position += header.len() + length;
    Ok(produced + length)
}

/// Appends `length` bytes to the output, which start `distance` bytes before its end at
/// `position`. The source and the target overlap when the distance is shorter than the length.
#[inline(always)]
fn copy_match(
    output: &mut [u8],
    position: usize,
    distance: usize,
    length: usize,
) -> Result<(), DecodeError> {
    let Some(start) = position.checked_sub(distance) else {
        return Err(DecodeError::DistanceTooFar);
    };
    let Some(region) = output.get_mut(start..position + length + COPY_MARGIN) else {
        return copy_match_near_end(output, position, distance, length);
    };
    let end = distance + length;
    let mut target = distance;
    if distance >= COPY_CHUNK {
        // Most matches fit into the first two chunks.
        copy_chunk(region, 0, target);
        copy_chunk(region, COPY_CHUNK, target + COPY_CHUNK);
        target += 2 * COPY_CHUNK;
        while target < end {
            copy_chunk(region, target - distance, target);
            target += COPY_CHUNK;
        }
    } else if distance == 1 {
        let value = region[0];
        region[1..end].fill(value);
    } else {
        // Each step doubles the length of the repeated pattern until a chunk fits into it.
        let mut pattern = distance;
        while target < end && pattern < COPY_CHUNK {
            copy_chunk(region, target - pattern, target);
            target += pattern;
            pattern *= 2;
        }
        while target < end {
            copy_chunk(region, target - pattern, target);
            target += COPY_CHUNK;
        }
    }
    Ok(())
}

/// Copies `COPY_CHUNK` bytes from `source` to `target`.
#[inline(always)]
fn copy_chunk(region: &mut [u8], source: usize, target: usize) {
    if let Some(chunk) = region[source..].first_chunk::<COPY_CHUNK>().copied()
        && let Some(target) = region[target..].first_chunk_mut::<COPY_CHUNK>()
    {
        *target = chunk;
    }
}

/// Copies a match that ends close to the end of the output or behind it.
#[cold]
fn copy_match_near_end(
    output: &mut [u8],
    position: usize,
    distance: usize,
    length: usize,
) -> Result<(), DecodeError> {
    let end = position + length;
    if end > output.len() {
        return Err(DecodeError::OutputTooSmall);
    }
    let mut target = position;
    while target < end {
        let step = (end - target).min(target - (position - distance));
        output.copy_within(position - distance..position - distance + step, target);
        target += step;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{
        DISTANCE_BASE, DISTANCE_EXTRA_BITS, LENGTH_BASE, LENGTH_EXTRA_BITS, MAXIMUM_CODE_LENGTH,
    };

    /// Sample compressed with level 1.
    const LEVEL_1: &[u8] = &[
        0x4A, 0x49, 0x2C, 0x49, 0x54, 0x70, 0x04, 0x93, 0x25, 0x45, 0x89, 0xC9, 0xD9, 0x0A, 0xEA,
        0x99, 0x79, 0x29, 0xA9, 0x15, 0x0A, 0xC8, 0x64, 0x4A, 0x66, 0x71, 0xB2, 0xC2, 0x4D, 0x88,
        0x48, 0x41, 0x51, 0x6A, 0x7A, 0x62, 0x01, 0x17, 0x58, 0x43, 0x62, 0x69, 0x4A, 0x66, 0xBE,
        0x42, 0x49, 0x46, 0xAA, 0x02, 0x54, 0x14, 0x4A, 0x41, 0x0C, 0xAA, 0x05, 0x49, 0x1C, 0x81,
        0xB0, 0x1F, 0x81, 0xD8, 0x10, 0x26, 0x58, 0x27, 0x84, 0x00, 0x19, 0x0B, 0x96, 0xC8, 0x48,
        0x55, 0xD0, 0x00, 0x31, 0x74, 0xC0, 0xE2, 0xA5, 0x20, 0xA6, 0x13, 0x54, 0x35, 0x48, 0x4D,
        0x71, 0x6A, 0x72, 0x49, 0x7E, 0x11, 0xCC, 0x12, 0x24, 0x09, 0xB0, 0x72, 0x88, 0xBB, 0x20,
        0x24, 0xD8, 0xA5, 0x10, 0x67, 0xAD, 0x85, 0xA8, 0x9B, 0x89, 0xAA, 0x19, 0xEA, 0x42, 0x88,
        0x12, 0x90, 0x3D, 0x20, 0x0C, 0x36, 0x06, 0x22, 0x74, 0x0F, 0xC9, 0x1C, 0x88, 0x61, 0x10,
        0x63, 0x50, 0x4D, 0x81, 0x28, 0x7A, 0x00, 0x56, 0x00, 0xD6, 0x0C, 0x26, 0x40, 0x46, 0x41,
        0x54, 0x03, 0x06, 0x25, 0x33, 0x52, 0xC1, 0x81, 0x03, 0x12, 0x07, 0x2B, 0x00, 0x13, 0x10,
        0xBD, 0x0A, 0x50, 0x03, 0x21, 0xB6, 0x42, 0x48, 0x34, 0xE3, 0xCC, 0xC0, 0x7C, 0xA8, 0x83,
        0x0D, 0xC0, 0x7A, 0x59, 0xC1, 0x24, 0x54, 0x08, 0x62, 0x09, 0x54, 0x2B, 0x28, 0x16, 0xE1,
        0xF6, 0x40, 0x64, 0x56, 0x43, 0xAD, 0x80, 0x52, 0xCB, 0x20, 0x16, 0x83, 0x14, 0x41, 0xE4,
        0xA1, 0xE2, 0x10, 0x03, 0x8C, 0x51, 0x78, 0x77, 0x21, 0x2A, 0xA0, 0x16, 0x41, 0x34, 0x42,
        0xD4, 0x81, 0xDD, 0x04, 0x11, 0x80, 0xEA, 0x80, 0x28, 0x45, 0x12, 0x07, 0x33, 0x13, 0x01,
    ];

    /// Sample compressed with level 6.
    const LEVEL_6: &[u8] = &[
        0x65, 0x51, 0x31, 0x0E, 0xC2, 0x30, 0x0C, 0x9C, 0x58, 0x78, 0x45, 0x36, 0x18, 0x18, 0x90,
        0x90, 0xD8, 0xE1, 0x27, 0x51, 0x12, 0xD1, 0x0A, 0x89, 0x56, 0x6D, 0x2A, 0xB1, 0xF0, 0x10,
        0x3E, 0xC0, 0x82, 0xF8, 0x05, 0x9F, 0x60, 0x00, 0x21, 0x5E, 0x82, 0xEC, 0x73, 0x1A, 0x07,
        0x86, 0x5C, 0x1C, 0xC7, 0xBE, 0x3B, 0x27, 0xDE, 0x46, 0x6B, 0x36, 0x9E, 0x30, 0x76, 0xD6,
        0xED, 0xCD, 0xAC, 0x3E, 0xF8, 0x70, 0x34, 0x1A, 0x7D, 0xDD, 0x3B, 0xF3, 0x40, 0xDC, 0x76,
        0x61, 0x67, 0xDB, 0x29, 0x37, 0xD8, 0xC1, 0xD7, 0x8D, 0x89, 0x55, 0x48, 0x59, 0xD9, 0x40,
        0x74, 0xA2, 0x8B, 0x3B, 0xE2, 0x0F, 0xC5, 0x08, 0xB9, 0x13, 0x40, 0xB4, 0x7C, 0x51, 0x05,
        0x33, 0x27, 0x58, 0x70, 0x7E, 0xA0, 0x70, 0x2B, 0xD5, 0x54, 0xD3, 0x07, 0x17, 0x9B, 0x2E,
        0x89, 0xA8, 0x0B, 0x2E, 0xFF, 0x73, 0x0A, 0x5B, 0x37, 0xD4, 0x9D, 0xCB, 0x66, 0xD9, 0xB2,
        0x73, 0x5A, 0x6A, 0x98, 0x97, 0xE2, 0x01, 0x19, 0x68, 0x4A, 0x16, 0x14, 0xBD, 0xB3, 0x07,
        0xBC, 0xDF, 0x38, 0x63, 0x04, 0x0A, 0xFD, 0x28, 0xA1, 0xEC, 0x26, 0x42, 0xA8, 0x02, 0x7F,
        0xE8, 0xD6, 0x7C, 0x16, 0xC5, 0x25, 0xA7, 0x26, 0x8C, 0xC5, 0x3B, 0x48, 0x6B, 0xD2, 0x57,
        0x1F, 0x79, 0x15, 0x09, 0xD9, 0x2E, 0x10, 0xCE, 0x26, 0x0B, 0x07, 0xAB, 0xE2, 0xF4, 0x44,
        0x45, 0x31, 0xAD, 0xF2, 0x88, 0x84, 0x74, 0xA8, 0xEF, 0xD0, 0x7F, 0xF0, 0x05,
    ];

    /// Sample compressed with level 9.
    const LEVEL_9: &[u8] = &[
        0x65, 0x51, 0x31, 0x0E, 0xC2, 0x30, 0x0C, 0x9C, 0x58, 0x78, 0x45, 0x36, 0x18, 0x18, 0x90,
        0x90, 0xD8, 0xE1, 0x27, 0x51, 0x13, 0x41, 0x85, 0x44, 0xAB, 0x34, 0x95, 0x58, 0x78, 0x08,
        0x1F, 0x60, 0x41, 0xFC, 0x82, 0x4F, 0x30, 0x80, 0x10, 0x2F, 0x01, 0xFB, 0xDC, 0xD6, 0x86,
        0x21, 0x67, 0xC7, 0xB1, 0xCF, 0xE7, 0x38, 0xF8, 0xEC, 0xDD, 0x2A, 0x10, 0xE6, 0xE4, 0x8B,
        0x9D, 0x9B, 0x94, 0xFB, 0x10, 0x0F, 0x4E, 0x63, 0x28, 0x9B, 0xC2, 0xDD, 0xE1, 0xD7, 0x29,
        0x6E, 0x7C, 0x3D, 0xE6, 0x02, 0xDF, 0x86, 0xB2, 0x72, 0x79, 0x1B, 0xBB, 0xA8, 0x18, 0x10,
        0x1D, 0xE9, 0xE1, 0x06, 0xFF, 0x4D, 0x3E, 0x5C, 0xAE, 0x04, 0x10, 0x2D, 0x3F, 0x7C, 0xCF,
        0x94, 0x60, 0xC6, 0xF1, 0x96, 0xDC, 0xB5, 0x64, 0x53, 0x4E, 0x13, 0x8B, 0x5C, 0x25, 0x67,
        0xD8, 0xF9, 0x81, 0xD3, 0xFF, 0x94, 0x42, 0xD6, 0x15, 0x79, 0x27, 0x5B, 0x2C, 0x66, 0x50,
        0x4E, 0x47, 0x0D, 0xF3, 0x54, 0x3C, 0x20, 0x03, 0x8D, 0x65, 0x41, 0xD2, 0x6B, 0xD0, 0x80,
        0xFF, 0xEB, 0x67, 0x14, 0x14, 0xFA, 0xBE, 0x85, 0x92, 0xDB, 0x11, 0xA2, 0x2B, 0xF0, 0x87,
        0x6E, 0xC9, 0x77, 0xE9, 0x38, 0xE7, 0xD0, 0x88, 0xD1, 0xFC, 0x83, 0x94, 0x76, 0xFD, 0xD5,
        0x22, 0x2F, 0xD2, 0x42, 0xCC, 0x19, 0x8D, 0x07, 0x91, 0x46, 0xC1, 0xC2, 0xDC, 0x1E, 0xC8,
        0x30, 0xD3, 0x2A, 0x8D, 0x08, 0x48, 0x85, 0x5A, 0x87, 0xDE, 0xC1, 0x07,
    ];

    /// Sample compressed with the fixed codes.
    const FIXED: &[u8] = &[
        0x4B, 0x49, 0x2C, 0x49, 0x54, 0x70, 0x4C, 0x01, 0x91, 0x25, 0x45, 0x89, 0xC9, 0xD9, 0x0A,
        0xEA, 0x99, 0x79, 0x29, 0xA9, 0x15, 0x0A, 0xC8, 0x64, 0x4A, 0x66, 0x71, 0xB2, 0xC2, 0x4D,
        0x08, 0xBB, 0xA0, 0x28, 0x35, 0x3D, 0xB1, 0x80, 0x0B, 0xAC, 0x21, 0xB1, 0x34, 0x25, 0x33,
        0x5F, 0xA1, 0x24, 0x23, 0x15, 0x26, 0x0A, 0xA5, 0x20, 0x06, 0xD5, 0x82, 0x24, 0x8E, 0x40,
        0xD8, 0x8F, 0x40, 0x6C, 0x08, 0x13, 0xAC, 0x13, 0x42, 0x80, 0x8C, 0x05, 0x4B, 0x00, 0xB1,
        0x06, 0x88, 0xD0, 0x01, 0x8B, 0x97, 0x82, 0x98, 0x4E, 0x50, 0xD5, 0x20, 0x35, 0xC5, 0xA9,
        0xC9, 0x25, 0xF9, 0x45, 0x0A, 0x28, 0xA6, 0x83, 0x25, 0xC0, 0xCA, 0x31, 0x5C, 0x0A, 0x71,
        0xD6, 0x5A, 0x88, 0xBA, 0x99, 0xA8, 0x9A, 0xA1, 0x14, 0xC2, 0xE5, 0x20, 0x8C, 0xE4, 0x99,
        0x7B, 0x48, 0xE6, 0x40, 0x0C, 0x83, 0x18, 0x83, 0x6A, 0x0A, 0x44, 0xD1, 0x03, 0x84, 0x1B,
        0x20, 0xE1, 0x07, 0xF7, 0x23, 0x94, 0x84, 0x1A, 0x0F, 0xB7, 0x02, 0xC9, 0xB9, 0x30, 0x03,
        0x21, 0xB6, 0x42, 0x48, 0x34, 0xE3, 0xCC, 0xC0, 0x7C, 0xA8, 0x8D, 0x06, 0x60, 0x21, 0x56,
        0x30, 0x89, 0x12, 0x0E, 0x50, 0xAD, 0x30, 0xFB, 0x91, 0x22, 0x72, 0x35, 0xD4, 0x0A, 0x28,
        0xB5, 0x0C, 0x62, 0x31, 0xC2, 0x91, 0x28, 0x2E, 0x30, 0x46, 0xE1, 0xDD, 0x85, 0xA8, 0x40,
        0xF1, 0x2D, 0x92, 0x1B, 0x21, 0x02, 0x50, 0x1D, 0x48, 0xD1, 0x81, 0x1C, 0x07, 0x00,
    ];

    /// Sample compressed without matches.
    const HUFFMAN_ONLY: &[u8] = &[
        0x05, 0xC1, 0x31, 0xAA, 0x50, 0x31, 0x10, 0x05, 0xD0, 0xCA, 0xE6, 0xAD, 0xE2, 0x76, 0x5A,
        0x58, 0x08, 0xC2, 0xEF, 0x75, 0x27, 0x97, 0x99, 0xE1, 0x65, 0x08, 0x24, 0x61, 0x72, 0x1F,
        0xA4, 0x71, 0x21, 0x6E, 0xC0, 0x46, 0xFE, 0x2E, 0xFE, 0x26, 0x2C, 0x14, 0x71, 0x25, 0x9E,
        0xE3, 0x14, 0xF1, 0xC5, 0x29, 0x42, 0x45, 0xEB, 0x78, 0x9F, 0xC3, 0xE3, 0x20, 0x87, 0xC7,
        0x41, 0x0E, 0x8F, 0x03, 0xCF, 0x6D, 0xF8, 0x95, 0xC3, 0xE3, 0x60, 0x55, 0xDC, 0x5C, 0x97,
        0x53, 0x04, 0x1F, 0xCF, 0x09, 0xB5, 0xC0, 0xAA, 0xB8, 0xB9, 0xAE, 0x55, 0x71, 0x73, 0x5D,
        0x2A, 0x5A, 0xC7, 0x37, 0xB5, 0xC0, 0x9B, 0x8A, 0xD6, 0xF1, 0x4F, 0x2D, 0xA0, 0xA2, 0x75,
        0x38, 0x45, 0x38, 0x45, 0x78, 0x6E, 0x83, 0x5A, 0x40, 0x2D, 0xF0, 0x41, 0x2D, 0xF0, 0xD1,
        0x29, 0xE2, 0x51, 0x0B, 0x7C, 0x55, 0xD1, 0x3A, 0x3C, 0xB7, 0x61, 0x87, 0x69, 0x16, 0x56,
        0xC5, 0xCD, 0x75, 0xA9, 0x68, 0x1D, 0x9E, 0xDB, 0xE0, 0x14, 0x91, 0xC3, 0xE3, 0x20, 0x87,
        0xC7, 0x81, 0xE7, 0x36, 0xF0, 0xF1, 0x9C, 0x78, 0x55, 0xD1, 0x3A, 0xBE, 0xEF, 0x30, 0xCD,
        0xC2, 0xAA, 0xB8, 0xB9, 0xAE, 0x55, 0x71, 0x73, 0x5D, 0x7C, 0x3C, 0x27, 0xD4, 0x02, 0x6A,
        0x01, 0xA7, 0x08, 0x3E, 0x9E, 0x13, 0x7F, 0x72, 0x78, 0x1C, 0x78, 0x6E, 0x83, 0xE7, 0x36,
        0x50, 0x45, 0xEB, 0xD8, 0x61, 0x9A, 0x85, 0x55, 0x71, 0x73, 0x5D, 0x39, 0x3C, 0x0E, 0xFE,
        0x7A, 0x6E, 0x83, 0x53, 0x84, 0x53, 0x84, 0x5A, 0x40, 0x45, 0xEB, 0x50, 0xD1, 0x3A, 0xD4,
        0x02, 0x6A, 0x01, 0xB5, 0x80, 0x53, 0x84, 0x53, 0x44, 0x0E, 0x8F, 0x03, 0xEC, 0x30, 0xCD,
        0x02, 0x1F, 0xCF, 0x09, 0x3E, 0x9E, 0x13, 0x9E, 0xDB, 0xE0, 0x14, 0xE1, 0x14, 0xF1, 0xE2,
        0xB9, 0x0D, 0xAB, 0xE2, 0xE6, 0xBA, 0x3E, 0x39, 0x45, 0xBC, 0x73, 0x8A, 0x58, 0x15, 0x37,
        0xD7, 0xA5, 0xA2, 0x75, 0xF0, 0xF1, 0x9C, 0x70, 0x8A, 0x50, 0x0B, 0x38, 0x45, 0xA8, 0x68,
        0x1D, 0x3F, 0x77, 0x98, 0x66, 0x61, 0x87, 0x69, 0x16, 0x7E, 0xE4, 0xF0, 0x38, 0x50, 0x0B,
        0xA8, 0x68, 0x1D, 0x3B, 0x4C, 0xB3, 0xC0, 0xC7, 0x73, 0xE2, 0xF3, 0x0E, 0xD3, 0x2C, 0xF0,
        0xF1, 0x9C, 0xF8, 0xAD, 0xA2, 0x75, 0xAC, 0x8A, 0x9B, 0xEB, 0xCA, 0xE1, 0x71, 0xC0, 0xC7,
        0x73, 0xC2, 0x73, 0x1B, 0x72, 0x78, 0x1C, 0xEC, 0x30, 0xCD, 0x82, 0x8A, 0xD6, 0xE1, 0xB9,
        0x0D, 0x39, 0x3C, 0x0E, 0x3C, 0xB7, 0x81, 0xFF, 0x01,
    ];

    /// Sample with runs, compressed with matches of distance 1.
    const RUN_LENGTH: &[u8] = &[
        0xED, 0xC1, 0xB1, 0x6D, 0x03, 0x31, 0x10, 0x04, 0x40, 0xC7, 0xAC, 0x62, 0x33, 0x39, 0x70,
        0x13, 0x72, 0x27, 0x8B, 0xBB, 0xC3, 0xF3, 0x40, 0x80, 0x4F, 0xDC, 0xAF, 0x00, 0x26, 0xEA,
        0x4E, 0x4D, 0x28, 0x75, 0x25, 0x6E, 0xC1, 0x05, 0x78, 0xC6, 0x29, 0xE2, 0xEE, 0x14, 0xA1,
        0xA2, 0x0D, 0xDC, 0x72, 0x7A, 0x6C, 0xE4, 0xF4, 0xD8, 0xC8, 0xE9, 0xB1, 0xE1, 0x79, 0x19,
        0xDE, 0x39, 0x3D, 0x36, 0x56, 0xC5, 0xC1, 0xD5, 0x9C, 0x22, 0xF8, 0xF0, 0x3C, 0xA1, 0x1E,
        0x58, 0x15, 0x07, 0x57, 0x5B, 0x15, 0x07, 0x57, 0x53, 0xD1, 0x06, 0x9E, 0xEA, 0x81, 0x97,
        0x8A, 0x36, 0xF0, 0xA3, 0x1E, 0x50, 0xD1, 0x06, 0x9C, 0x22, 0x9C, 0x22, 0x3C, 0x2F, 0x83,
        0x7A, 0x40, 0x3D, 0xF0, 0xA9, 0x1E, 0xF8, 0x72, 0x8A, 0x78, 0xA8, 0x07, 0xBE, 0x55, 0xB4,
        0x01, 0xCF, 0xCB, 0x70, 0x85, 0xE9, 0x2C, 0xAC, 0x8A, 0x83, 0xAB, 0xA9, 0x68, 0x03, 0x9E,
        0x97, 0xC1, 0x29, 0x22, 0xA7, 0xC7, 0xC6, 0xC7, 0xBF, 0x3F, 0x73, 0x8A, 0xB8, 0x3B, 0x45,
        0xA8, 0x68, 0x03, 0xB7, 0x9C, 0x1E, 0x1B, 0x39, 0x3D, 0x36, 0x72, 0x7A, 0x6C, 0x78, 0x5E,
        0x86, 0x77, 0x4E, 0x8F, 0x8D, 0x55, 0x71, 0x70, 0x35, 0xA7, 0x08, 0x3E, 0x3C, 0x4F, 0xA8,
        0x07, 0x56, 0xC5, 0xC1, 0xD5, 0x56, 0xC5, 0xC1, 0xD5, 0x54, 0xB4, 0x81, 0xA7, 0x7A, 0xE0,
        0xA5, 0xA2, 0xFD, 0x02,
    ];

    /// Words of the sample.
    const WORDS: [&[u8]; 8] = [
        b"sector ",
        b"track ",
        b"disc ",
        b"index ",
        b"pregap\n",
        b"audio ",
        b"data ",
        b"the ",
    ];

    /// Steps a linear congruential generator.
    fn next_random(state: &mut u32) -> u32 {
        *state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        *state >> 16
    }

    /// Returns the data of the constant streams: 600 bytes of words and single random bytes.
    fn sample() -> Vec<u8> {
        let mut state = 1;
        let mut data = Vec::new();
        while data.len() < 600 {
            let random = next_random(&mut state);
            data.extend_from_slice(WORDS[random as usize & 7]);
            if random >> 3 & 3 == 0 {
                data.push((random >> 8) as u8);
            }
        }
        data.truncate(600);
        data
    }

    /// Returns the data of the constant stream with runs.
    fn sample_with_runs() -> Vec<u8> {
        let sample = sample();
        [&sample[..200], &[0; 300], &sample[..100]].concat()
    }

    /// Returns all constant streams with their data.
    fn constant_streams() -> Vec<(&'static str, &'static [u8], Vec<u8>)> {
        vec![
            ("level 1", LEVEL_1, sample()),
            ("level 6", LEVEL_6, sample()),
            ("level 9", LEVEL_9, sample()),
            ("fixed", FIXED, sample()),
            ("huffman only", HUFFMAN_ONLY, sample()),
            ("run length", RUN_LENGTH, sample_with_runs()),
        ]
    }

    /// Writes hand made streams.
    #[derive(Default)]
    struct BitWriter {
        /// The complete bytes.
        bytes: Vec<u8>,
        /// Bits after the last complete byte.
        buffer: u32,
        /// Number of bits in `buffer`.
        count: u32,
    }

    impl BitWriter {
        /// Appends the lowest `count` bits of `value`, the lowest one first.
        fn bits(&mut self, value: usize, count: u32) {
            for index in 0..count {
                self.buffer |= ((value >> index & 1) as u32) << self.count;
                self.count += 1;
                if self.count == 8 {
                    self.bytes.push(self.buffer as u8);
                    self.buffer = 0;
                    self.count = 0;
                }
            }
        }

        /// Appends `count` zero bits.
        fn zeros(&mut self, count: usize) {
            for _ in 0..count {
                self.bits(0, 1);
            }
        }

        /// Appends the canonical code of `symbol`, the highest bit first.
        fn symbol(&mut self, code_lengths: &[u8], symbol: usize) {
            let length = code_lengths[symbol];
            assert!(length > 0);
            let mut code = 0;
            for shorter in 1..=length {
                code <<= 1;
                for (other, &other_length) in code_lengths.iter().enumerate() {
                    if other_length == shorter && (shorter < length || other < symbol) {
                        code += 1;
                    }
                }
            }
            for bit in (0..length).rev() {
                self.bits(code >> bit & 1, 1);
            }
        }

        /// Appends a match of the length `length` and the distance `distance`.
        fn copy(&mut self, codes: &Codes, length: usize, distance: usize) {
            let index = LENGTH_BASE
                .iter()
                .rposition(|&base| usize::from(base) <= length);
            let index = index.unwrap();
            self.symbol(&codes.literal_length, 257 + index);
            self.bits(
                length - usize::from(LENGTH_BASE[index]),
                u32::from(LENGTH_EXTRA_BITS[index]),
            );
            let index = DISTANCE_BASE
                .iter()
                .rposition(|&base| usize::from(base) <= distance)
                .unwrap();
            self.symbol(&codes.distance, index);
            self.bits(
                distance - usize::from(DISTANCE_BASE[index]),
                u32::from(DISTANCE_EXTRA_BITS[index]),
            );
        }

        /// Appends a stored block.
        fn stored_block(&mut self, is_final: bool, data: &[u8]) {
            self.bits(usize::from(is_final), 1);
            self.bits(0, 2);
            self.bits(0, (8 - self.count) % 8);
            self.bits(data.len(), 16);
            self.bits(!data.len() & 0xFFFF, 16);
            for &byte in data {
                self.bits(usize::from(byte), 8);
            }
        }

        /// Appends the header of a block with the fixed codes.
        fn fixed_block(&mut self, is_final: bool) {
            self.bits(usize::from(is_final), 1);
            self.bits(1, 2);
        }

        /// Appends the header of a dynamic block. Every code length takes four bits.
        fn dynamic_block(&mut self, is_final: bool, codes: &Codes) {
            self.bits(usize::from(is_final), 1);
            self.bits(2, 2);
            self.bits(codes.literal_length.len() - 257, 5);
            self.bits(codes.distance.len() - 1, 5);
            self.bits(15, 4);
            let mut code_length_code = [4u8; CODE_LENGTH_SYMBOL_COUNT];
            code_length_code[16..].fill(0);
            for symbol in CODE_LENGTH_ORDER {
                self.bits(usize::from(code_length_code[usize::from(symbol)]), 3);
            }
            for &length in codes.literal_length.iter().chain(&codes.distance) {
                self.symbol(&code_length_code, usize::from(length));
            }
        }

        /// Returns the stream.
        fn finish(mut self) -> Vec<u8> {
            self.bits(0, (8 - self.count) % 8);
            self.bytes
        }
    }

    /// Code lengths of a block.
    #[derive(Clone)]
    struct Codes {
        /// Code lengths of the literal/length alphabet.
        literal_length: Vec<u8>,
        /// Code lengths of the distance alphabet.
        distance: Vec<u8>,
    }

    impl Codes {
        /// Returns the fixed codes.
        fn fixed() -> Self {
            Self {
                literal_length: FIXED_LITERAL_LENGTH_CODE_LENGTHS.to_vec(),
                distance: FIXED_DISTANCE_CODE_LENGTHS.to_vec(),
            }
        }

        /// Returns codes with the given symbols and lengths. All other symbols are unused.
        fn new(literal_length: &[(usize, u8)], distance: &[(usize, u8)]) -> Self {
            let mut codes = Self {
                literal_length: vec![0; 286],
                distance: vec![0; 30],
            };
            for &(symbol, length) in literal_length {
                codes.literal_length[symbol] = length;
            }
            for &(symbol, length) in distance {
                codes.distance[symbol] = length;
            }
            codes
        }
    }

    /// Decodes a stream into a new buffer of `size` bytes and checks that it is used up.
    fn decode_all(stream: &[u8], size: usize) -> Result<Vec<u8>, DecodeError> {
        let mut output = vec![0xAA; size];
        let lengths = Decoder::new().decode(stream, &mut output)?;
        assert_eq!(lengths.consumed, stream.len());
        output.truncate(lengths.produced);
        Ok(output)
    }

    /// Checks a stream with an output of the exact size and with a larger one.
    fn check(stream: &[u8], expected: &[u8]) {
        for slack in [0, 1, 40, 1000] {
            let output = decode_all(stream, expected.len() + slack);
            assert!(output.as_deref() == Ok(expected), "slack {slack}");
        }
    }

    #[test]
    fn streams_of_an_encoder() {
        for (name, stream, data) in constant_streams() {
            println!("{name}");
            check(stream, &data);
        }
    }

    #[test]
    fn one_decoder_decodes_many_streams() {
        let mut decoder = Decoder::default();
        let mut output = [0; 600];
        for _ in 0..3 {
            for (name, stream, data) in constant_streams() {
                assert!(decoder.decode(&stream[..100], &mut output).is_err());
                let lengths = decoder.decode(stream, &mut output).unwrap();
                assert_eq!((lengths.consumed, lengths.produced), (stream.len(), 600));
                assert!(output == data[..], "{name}");
            }
        }
    }

    #[test]
    fn consumed_length_ignores_the_bytes_after_the_stream() {
        let mut streams = constant_streams();
        streams.push(("empty fixed", &[0x03, 0x00], Vec::new()));
        streams.push(("empty stored", &[0x01, 0, 0, 0xFF, 0xFF], Vec::new()));
        for (name, stream, data) in streams {
            for trailing in 0..=16 {
                for fill in [0x00, 0xFF] {
                    let mut input = stream.to_vec();
                    input.resize(stream.len() + trailing, fill);
                    let mut output = vec![0; data.len()];
                    let lengths = Decoder::new().decode(&input, &mut output);
                    let expected = DecodedLengths {
                        consumed: stream.len(),
                        produced: data.len(),
                    };
                    assert_eq!(lengths, Ok(expected), "{name}, {trailing} bytes");
                    assert!(output == data, "{name}, {trailing} bytes");
                }
            }
        }
    }

    #[test]
    fn blocks_of_all_types_in_one_stream() {
        let data = sample();
        let fixed = Codes::fixed();
        let dynamic = Codes::new(&[(97, 2), (98, 2), (256, 2), (257, 2)], &[(0, 1), (3, 1)]);
        let mut writer = BitWriter::default();
        writer.fixed_block(false);
        writer.symbol(&fixed.literal_length, usize::from(b'x'));
        writer.symbol(&fixed.literal_length, 256);
        writer.stored_block(false, &data);
        writer.stored_block(false, &[]);
        writer.dynamic_block(false, &dynamic);
        writer.symbol(&dynamic.literal_length, 97);
        writer.symbol(&dynamic.literal_length, 98);
        writer.copy(&dynamic, 3, 4);
        writer.symbol(&dynamic.literal_length, 256);
        writer.stored_block(false, b"stored");
        writer.fixed_block(true);
        writer.copy(&fixed, 20, 611);
        writer.symbol(&fixed.literal_length, 256);

        let mut expected = b"x".to_vec();
        expected.extend_from_slice(&data);
        expected.extend_from_slice(b"ab");
        expected.extend_from_within(599..602);
        expected.extend_from_slice(b"stored");
        let start = expected.len() - 611;
        expected.extend_from_within(start..start + 20);
        check(&writer.finish(), &expected);
    }

    #[test]
    fn largest_stored_block() {
        let data: Vec<u8> = (0..65535u32)
            .map(|index| ((index * 7) >> 3) as u8)
            .collect();
        let mut writer = BitWriter::default();
        writer.stored_block(true, &data);
        check(&writer.finish(), &data);
    }

    #[test]
    fn copies_of_all_short_distances() {
        let codes = Codes::fixed();
        for distance in 1..=40 {
            for length in (3..=80).chain([100, 129, 257, 258]) {
                let mut writer = BitWriter::default();
                writer.fixed_block(true);
                let mut expected = Vec::new();
                for index in 0..distance {
                    writer.symbol(&codes.literal_length, 60 + index);
                    expected.push(60 + index as u8);
                }
                for _ in 0..2 {
                    writer.copy(&codes, length, distance);
                    for _ in 0..length {
                        expected.push(expected[expected.len() - distance]);
                    }
                }
                writer.symbol(&codes.literal_length, 256);
                let stream = writer.finish();
                for slack in [0, 1, 31, 32, 33, 300] {
                    let output = decode_all(&stream, expected.len() + slack);
                    assert!(
                        output.as_ref() == Ok(&expected),
                        "distance {distance}, length {length}, slack {slack}"
                    );
                }
            }
        }
    }

    #[test]
    fn both_codes_of_the_longest_match() {
        let codes = Codes::fixed();
        let mut writer = BitWriter::default();
        writer.fixed_block(true);
        writer.symbol(&codes.literal_length, 1);
        writer.copy(&codes, 258, 1);
        writer.symbol(&codes.literal_length, 284);
        writer.bits(31, 5);
        writer.symbol(&codes.distance, 0);
        writer.symbol(&codes.literal_length, 256);
        check(&writer.finish(), &[1; 1 + 2 * 258]);
    }

    #[test]
    fn largest_distance() {
        let mut state = 5;
        let data: Vec<u8> = (0..32768).map(|_| next_random(&mut state) as u8).collect();
        let codes = Codes::fixed();
        for (distance, valid) in [(32768, true), (32767, true), (32768, false)] {
            let mut writer = BitWriter::default();
            let start = usize::from(!valid);
            writer.stored_block(false, &data[start..]);
            writer.fixed_block(true);
            writer.copy(&codes, 200, distance);
            writer.symbol(&codes.literal_length, 256);
            let stream = writer.finish();
            if valid {
                let source = data.len() - distance;
                let expected = [&data[..], &data[source..source + 200]].concat();
                check(&stream, &expected);
            } else {
                assert_eq!(decode_all(&stream, 40000), Err(DecodeError::DistanceTooFar));
            }
        }
    }

    #[test]
    fn codes_of_fifteen_bits() {
        let mut literal_length: Vec<(usize, u8)> = (1..=13)
            .map(|length| (100 + usize::from(length), length))
            .collect();
        literal_length.extend([(256, 15), (284, 15), (7, 14)]);
        let mut distance: Vec<(usize, u8)> = (1..=14)
            .map(|length| (usize::from(length), length))
            .collect();
        distance.extend([(0, 15), (26, 15)]);
        let codes = Codes::new(&literal_length, &distance);
        let mut writer = BitWriter::default();
        let mut expected = sample().repeat(25);
        writer.stored_block(false, &expected);
        writer.dynamic_block(true, &codes);
        for _ in 0..20 {
            for &(symbol, _) in literal_length.iter().filter(|(symbol, _)| *symbol < 256) {
                writer.symbol(&codes.literal_length, symbol);
                expected.push(symbol as u8);
            }
            for (length, distance) in [(258, 1), (227, 8193 + 4095), (240, 5)] {
                // Symbol 284 codes all of these lengths.
                writer.symbol(&codes.literal_length, 284);
                writer.bits(length - 227, 5);
                let index = DISTANCE_BASE.iter().rposition(|&base| base <= distance);
                let index = index.unwrap();
                writer.symbol(&codes.distance, index);
                writer.bits(
                    usize::from(distance - DISTANCE_BASE[index]),
                    u32::from(DISTANCE_EXTRA_BITS[index]),
                );
                for _ in 0..length {
                    expected.push(expected[expected.len() - usize::from(distance)]);
                }
            }
        }
        writer.symbol(&codes.literal_length, 256);
        assert_eq!(
            codes.literal_length.iter().max(),
            Some(&(MAXIMUM_CODE_LENGTH as u8))
        );
        check(&writer.finish(), &expected);
    }

    #[test]
    fn single_distance_code() {
        let codes = Codes::new(&[(97, 1), (256, 2), (257, 2)], &[(1, 1)]);
        let mut writer = BitWriter::default();
        writer.dynamic_block(true, &codes);
        writer.symbol(&codes.literal_length, 97);
        writer.symbol(&codes.literal_length, 97);
        for _ in 0..50 {
            writer.copy(&codes, 3, 2);
        }
        writer.symbol(&codes.literal_length, 256);
        check(&writer.finish(), &[97; 152]);
    }

    #[test]
    fn no_distance_code() {
        let codes = Codes::new(&[(97, 1), (256, 2), (257, 2)], &[]);
        let mut writer = BitWriter::default();
        writer.dynamic_block(true, &codes);
        for _ in 0..200 {
            writer.symbol(&codes.literal_length, 97);
        }
        writer.symbol(&codes.literal_length, 256);
        check(&writer.finish(), &[97; 200]);
    }

    #[test]
    fn only_the_end_of_block_code() {
        let codes = Codes::new(&[(256, 1)], &[]);
        let mut writer = BitWriter::default();
        writer.dynamic_block(true, &codes);
        writer.symbol(&codes.literal_length, 256);
        check(&writer.finish(), &[]);
    }

    #[test]
    fn repeated_code_lengths_cross_into_the_distance_code() {
        // The symbols 0, 1, 16 and 18 have codes of two bits.
        let mut code_length_code = [0u8; CODE_LENGTH_SYMBOL_COUNT];
        for symbol in [0, 1, 16, 18] {
            code_length_code[symbol] = 2;
        }
        let mut writer = BitWriter::default();
        writer.bits(0b101, 3);
        writer.bits(0, 5);
        writer.bits(1, 5);
        writer.bits(15, 4);
        for symbol in CODE_LENGTH_ORDER {
            writer.bits(usize::from(code_length_code[usize::from(symbol)]), 3);
        }
        writer.symbol(&code_length_code, 18);
        writer.bits(127, 7);
        writer.symbol(&code_length_code, 18);
        writer.bits(255 - 138 - 11, 7);
        writer.symbol(&code_length_code, 1);
        let repeat = |mut writer: BitWriter, extra_bits| {
            writer.symbol(&code_length_code, 16);
            writer.bits(extra_bits, 2);
            // The code of the end of the block.
            writer.bits(1, 1);
            writer.finish()
        };
        let copy = BitWriter {
            bytes: writer.bytes.clone(),
            ..writer
        };
        check(&repeat(copy, 0), &[]);
        assert_eq!(
            decode_all(&repeat(writer, 1), 10),
            Err(DecodeError::InvalidCodeLengths)
        );
    }

    #[test]
    fn output_too_small() {
        for (name, stream, data) in constant_streams() {
            for size in 0..data.len() {
                assert_eq!(
                    decode_all(stream, size),
                    Err(DecodeError::OutputTooSmall),
                    "{name}, {size} bytes"
                );
            }
        }
        let mut writer = BitWriter::default();
        writer.stored_block(true, &[1, 2, 3]);
        assert_eq!(
            decode_all(&writer.finish(), 2),
            Err(DecodeError::OutputTooSmall)
        );
    }

    #[test]
    fn truncated_input() {
        for (name, stream, data) in constant_streams() {
            for length in 0..stream.len() {
                assert_eq!(
                    decode_all(&stream[..length], data.len() + 100),
                    Err(DecodeError::TruncatedInput),
                    "{name}, {length} bytes"
                );
            }
        }
        let mut writer = BitWriter::default();
        writer.stored_block(true, &[1, 2, 3]);
        let stream = writer.finish();
        for length in 0..stream.len() {
            assert_eq!(
                decode_all(&stream[..length], 10),
                Err(DecodeError::TruncatedInput)
            );
        }
    }

    #[test]
    fn reserved_block_type() {
        assert_eq!(decode_all(&[0x07], 10), Err(DecodeError::ReservedBlockType));
    }

    #[test]
    fn wrong_length_check_of_a_stored_block() {
        assert_eq!(
            decode_all(&[0x01, 1, 0, 0xFF, 0xFF, 0], 10),
            Err(DecodeError::StoredLengthMismatch)
        );
    }

    #[test]
    fn invalid_code_lengths() {
        let distance = [(0, 1), (1, 1)];
        for (name, codes) in [
            (
                "oversubscribed",
                Codes::new(&[(97, 1), (98, 1), (256, 1)], &distance),
            ),
            (
                "incomplete",
                Codes::new(&[(97, 2), (98, 2), (256, 2)], &distance),
            ),
            (
                "no end of block",
                Codes::new(&[(97, 1), (98, 1)], &distance),
            ),
            (
                "oversubscribed distances",
                Codes::new(&[(97, 1), (256, 1)], &[(0, 1), (1, 1), (2, 1)]),
            ),
            (
                "incomplete distances",
                Codes::new(&[(97, 1), (256, 1)], &[(0, 2), (1, 2)]),
            ),
            (
                "single distance of two bits",
                Codes::new(&[(97, 1), (256, 1)], &[(0, 2)]),
            ),
        ] {
            let mut writer = BitWriter::default();
            writer.dynamic_block(true, &codes);
            writer.zeros(200);
            assert_eq!(
                decode_all(&writer.finish(), 10),
                Err(DecodeError::InvalidCodeLengths),
                "{name}"
            );
        }

        let mut too_many_codes = Codes::new(&[(97, 1), (256, 1)], &distance);
        too_many_codes.literal_length.push(0);
        let mut writer = BitWriter::default();
        writer.dynamic_block(true, &too_many_codes);
        assert_eq!(
            decode_all(&writer.finish(), 10),
            Err(DecodeError::InvalidCodeLengths)
        );
    }

    #[test]
    fn repeat_without_a_previous_code_length() {
        let mut code_length_code = [0u8; CODE_LENGTH_SYMBOL_COUNT];
        code_length_code[1] = 1;
        code_length_code[16] = 1;
        let mut writer = BitWriter::default();
        writer.bits(0b101, 3);
        writer.bits(0, 10);
        writer.bits(15, 4);
        for symbol in CODE_LENGTH_ORDER {
            writer.bits(usize::from(code_length_code[usize::from(symbol)]), 3);
        }
        writer.symbol(&code_length_code, 16);
        writer.zeros(100);
        assert_eq!(
            decode_all(&writer.finish(), 10),
            Err(DecodeError::InvalidCodeLengths)
        );
    }

    #[test]
    fn invalid_symbols() {
        let fixed = Codes::fixed();
        let single_distance = Codes::new(&[(97, 1), (256, 2), (257, 2)], &[(0, 1)]);
        let no_distance = Codes::new(&[(97, 1), (256, 2), (257, 2)], &[]);
        // Both decode loops see each case: the bits after the symbol select the loop.
        for bits_after in [16, 300] {
            let mut streams = Vec::new();
            for symbol in [286, 287] {
                let mut writer = BitWriter::default();
                writer.fixed_block(true);
                writer.symbol(&fixed.literal_length, symbol);
                streams.push(writer);
            }
            for symbol in [30, 31] {
                let mut writer = BitWriter::default();
                writer.fixed_block(true);
                writer.symbol(&fixed.literal_length, 97);
                writer.symbol(&fixed.literal_length, 257);
                writer.symbol(&fixed.distance, symbol);
                streams.push(writer);
            }
            for codes in [&single_distance, &no_distance] {
                let mut writer = BitWriter::default();
                writer.dynamic_block(true, codes);
                writer.symbol(&codes.literal_length, 97);
                writer.symbol(&codes.literal_length, 257);
                writer.bits(1, 1);
                streams.push(writer);
            }
            for (index, mut writer) in streams.into_iter().enumerate() {
                writer.zeros(bits_after);
                assert_eq!(
                    decode_all(&writer.finish(), 100),
                    Err(DecodeError::InvalidSymbol),
                    "stream {index}, {bits_after} bits"
                );
            }
        }
    }

    #[test]
    fn distance_before_the_start_of_the_output() {
        let codes = Codes::fixed();
        for bits_after in [0, 300] {
            for (literals, distance) in [(0, 1), (1, 2), (3, 4), (3, 32768)] {
                let mut writer = BitWriter::default();
                writer.fixed_block(true);
                for _ in 0..literals {
                    writer.symbol(&codes.literal_length, 97);
                }
                writer.copy(&codes, 3, distance);
                writer.symbol(&codes.literal_length, 256);
                writer.zeros(bits_after);
                assert_eq!(
                    decode_all(&writer.finish(), 100),
                    Err(DecodeError::DistanceTooFar)
                );
            }
        }
    }

    #[test]
    fn damaged_streams_give_a_result_or_an_error() {
        let mut state = 99;
        let mut decoder = Decoder::new();
        let mut output = [0; 2000];
        let mut failures = 0;
        for _ in 0..5000 {
            for (_, stream, _) in constant_streams() {
                let mut input = stream.to_vec();
                for _ in 0..=next_random(&mut state) % 3 {
                    // Half of the damage hits the header with the code lengths.
                    let range = if next_random(&mut state) & 1 == 0 {
                        60
                    } else {
                        input.len()
                    };
                    let index = next_random(&mut state) as usize % range;
                    input[index] = next_random(&mut state) as u8;
                }
                let size = 400 + next_random(&mut state) as usize % 1600;
                match decoder.decode(&input, &mut output[..size]) {
                    Ok(lengths) => {
                        assert!(lengths.consumed <= input.len() && lengths.produced <= size);
                    }
                    Err(_) => failures += 1,
                }
            }
        }
        assert!(failures > 1000);
    }

    #[test]
    fn random_input_gives_a_result_or_an_error() {
        let mut state = 7;
        let mut decoder = Decoder::new();
        let mut output = [0; 1000];
        for _ in 0..50000 {
            let length = next_random(&mut state) as usize % 200;
            let input: Vec<u8> = (0..length).map(|_| next_random(&mut state) as u8).collect();
            if let Ok(lengths) = decoder.decode(&input, &mut output) {
                assert!(lengths.consumed <= length && lengths.produced <= output.len());
            }
        }
    }
}
