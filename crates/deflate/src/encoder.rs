//! Encoder of raw Deflate streams.

use alloc::vec::Vec;
use core::fmt;

use crate::{
    bit_writer::BitWriter,
    block::{STORED_BLOCK_OVERHEAD, stored_block_bits},
    block_splitter::{Block, BlockSplitter},
    format::{MAXIMUM_DISTANCE, MAXIMUM_STORED_LENGTH},
    match_finder::MatchFinder,
    parser::parse,
    symbols::Token,
};

/// Number of input bytes that are encoded at once. It bounds the memory of the encoder.
const CHUNK_LENGTH: usize = 4 * MAXIMUM_STORED_LENGTH;

/// Cause of a failed encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The stream holds more bytes than the output slice takes.
    OutputTooSmall,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::OutputTooSmall => "the deflate stream does not fit into the output",
        })
    }
}

impl core::error::Error for EncodeError {}

/// Returns the largest possible length of a stream for an input length.
pub const fn maximum_encoded_length(input_length: usize) -> usize {
    let block_count = if input_length == 0 {
        1
    } else {
        input_length.div_ceil(MAXIMUM_STORED_LENGTH)
    };
    input_length + block_count * STORED_BLOCK_OVERHEAD
}

/// Encoder of raw Deflate streams.
///
/// The encoder is reusable for any number of independent inputs. Its buffers grow up to the
/// needs of the largest input. The memory for large inputs has a fixed bound.
#[derive(Default)]
pub struct Encoder {
    /// Match finder with the last bytes before the present chunk.
    match_finder: MatchFinder,
    /// Divides the present chunk into blocks.
    splitter: BlockSplitter,
    /// Tokens of the present chunk.
    tokens: Vec<Token>,
    /// Blocks of the present chunk.
    blocks: Vec<Block>,
}

impl Encoder {
    /// Creates an encoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Encodes `input` as one complete stream at the start of `output` and returns its length.
    ///
    /// The same input always gives the same stream. After an error the contents of `output` are
    /// unspecified.
    pub fn encode(&mut self, input: &[u8], output: &mut [u8]) -> Result<usize, EncodeError> {
        let output_bits = output.len() as u64 * 8;
        let mut writer = BitWriter::new(output);
        self.match_finder.start_text(input.len());
        let mut start = 0;
        loop {
            let end = input.len().min(start + CHUNK_LENGTH);
            let chunk = &input[start..end];
            let context = start.min(MAXIMUM_DISTANCE);
            self.match_finder.start_chunk(context, chunk.len());
            parse(
                &mut self.match_finder,
                &input[start - context..end],
                context,
                &mut self.tokens,
            );
            self.splitter.split(chunk, &self.tokens, &mut self.blocks);
            store_incompressible_data(&mut self.blocks, chunk.len(), writer.bit_position());
            debug_assert!(blocks_cover(&self.blocks, chunk.len()));
            for (index, block) in self.blocks.iter().enumerate() {
                let block_end = writer.bit_position() + block.coding.bits;
                if block_end > output_bits {
                    return Err(EncodeError::OutputTooSmall);
                }
                block.coding.write(
                    &mut writer,
                    &chunk[block.data.clone()],
                    &self.tokens[block.tokens.clone()],
                    end == input.len() && index + 1 == self.blocks.len(),
                );
                debug_assert_eq!(writer.bit_position(), block_end);
            }
            start = end;
            if start == input.len() {
                return Ok(writer.finish());
            }
        }
    }
}

/// Uses stored blocks where they are not larger. `blocks` cover `length` bytes and start at
/// `bit_position`.
fn store_incompressible_data(blocks: &mut Vec<Block>, length: usize, bit_position: u64) {
    let mut end_position = bit_position;
    for block in &mut *blocks {
        block
            .coding
            .store_if_smaller(stored_block_bits(end_position, block.data.len()));
        end_position += block.coding.bits;
    }

    // Stored blocks for all bytes bound the length of the stream.
    let stored_bits = stored_block_bits(bit_position, length);
    if stored_bits <= end_position - bit_position {
        blocks.clear();
        blocks.push(Block::new_stored(0..length, stored_bits));
    }
}

/// Tests if `blocks` cover `length` bytes in order and without a gap.
fn blocks_cover(blocks: &[Block], length: usize) -> bool {
    let end = blocks.iter().try_fold(0, |end, block| {
        (block.data.start == end).then_some(block.data.end)
    });
    end == Some(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block::BlockKind,
        decoder::Decoder,
        format::{DISTANCE_BASE, MAXIMUM_MATCH_LENGTH, MINIMUM_MATCH_LENGTH},
        test_data::{Random, fibonacci_word},
    };

    /// Encodes `input` and checks the round trip and the exact output size.
    fn check(encoder: &mut Encoder, input: &[u8]) -> Vec<u8> {
        let mut output = vec![0xAA; maximum_encoded_length(input.len())];
        let length = encoder.encode(input, &mut output).unwrap();
        output.truncate(length);

        let mut exact = vec![0x55; length];
        assert_eq!(encoder.encode(input, &mut exact), Ok(length));
        assert_eq!(exact, output);
        assert_eq!(
            encoder.encode(input, &mut exact[..length - 1]),
            Err(EncodeError::OutputTooSmall)
        );

        // Bytes after the stream and space after the data show the exact lengths.
        exact.extend_from_slice(&[0xFF; 20]);
        let mut decoded = vec![0; input.len() + 20];
        let lengths = Decoder::new().decode(&exact, &mut decoded).unwrap();
        assert_eq!(lengths.consumed, length);
        assert_eq!(lengths.produced, input.len());
        assert!(decoded[..input.len()] == *input);
        output
    }

    /// Records with counters, text and noise in changing proportions.
    fn structured_data(random: &mut Random, length: usize) -> Vec<u8> {
        let mut data = Vec::new();
        while data.len() < length {
            match random.below(4) {
                0 => {
                    let count = random.below(300);
                    data.extend(random.bytes(count, 256));
                }
                1 => data.extend(vec![random.below(3) as u8; random.below(700)]),
                2 => {
                    for record in 0..random.below(60) as u32 {
                        data.extend_from_slice(&(record * 12).to_le_bytes());
                        data.extend_from_slice(b"record ");
                    }
                }
                _ => {
                    let start = random.below(data.len() + 1);
                    let end = data.len().min(start + random.below(400));
                    data.extend_from_within(start..end);
                }
            }
        }
        data.truncate(length);
        data
    }

    #[test]
    fn empty_input() {
        assert_eq!(check(&mut Encoder::new(), &[]), [3, 0]);
    }

    #[test]
    fn short_inputs() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(1);
        for length in 1..200 {
            for alphabet in [1, 2, 20, 256] {
                check(&mut encoder, &random.bytes(length, alphabet));
            }
        }
    }

    #[test]
    fn structured_inputs() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(2);
        for length in [768, 2352, 18816, 40000, 100000] {
            for _ in 0..4 {
                let input = structured_data(&mut random, length);
                assert!(check(&mut encoder, &input).len() < length);
            }
        }
    }

    #[test]
    fn inputs_with_long_matches() {
        let mut encoder = Encoder::new();
        for length in [18816, 65536, 300000] {
            let mut run = vec![0; length];
            assert!(check(&mut encoder, &run).len() < length / 400);
            run[length / 2] = 1;
            assert!(check(&mut encoder, &run).len() < length / 400);
            let pattern: Vec<u8> = (0..length).map(|index| (index % 7) as u8).collect();
            assert!(check(&mut encoder, &pattern).len() < length / 300);
            assert!(check(&mut encoder, &fibonacci_word(length)).len() < length / 50);
        }
    }

    #[test]
    fn every_match_length() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(3);
        for length in MINIMUM_MATCH_LENGTH..=MAXIMUM_MATCH_LENGTH {
            let block = random.bytes(length, 256);
            let mut input = block.clone();
            input.extend_from_slice(b"--");
            input.extend_from_slice(&block);
            check(&mut encoder, &input);
        }
    }

    #[test]
    fn distances_at_the_borders_of_every_symbol() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(4);
        let block = random.bytes(200, 256);
        for base in DISTANCE_BASE.map(usize::from).into_iter().chain([32769]) {
            for distance in [base - 1, base] {
                if distance < block.len() {
                    let mut input = random.bytes(distance, 256);
                    for index in 0..300 {
                        input.push(input.get(index).copied().unwrap_or_default());
                    }
                    check(&mut encoder, &input);
                    continue;
                }
                let mut input = block.clone();
                input.resize(distance, 0);
                input.extend_from_slice(&block);
                let length = check(&mut encoder, &input).len();
                // Only a match keeps the second copy of the noise small.
                assert_eq!(length < 430, distance <= MAXIMUM_DISTANCE);
            }
        }
    }

    #[test]
    fn matches_reach_into_the_chunk_before() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(5);
        let noise = random.bytes(MAXIMUM_DISTANCE, 256);
        let mut input = vec![0; CHUNK_LENGTH - noise.len()];
        input.extend_from_slice(&noise);
        input.extend_from_slice(&noise);
        assert!(check(&mut encoder, &input).len() < noise.len() + 1500);
    }

    #[test]
    fn random_data_keeps_the_largest_length() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(6);
        let noise = random.bytes(CHUNK_LENGTH + 70000, 256);
        for length in [100, 18816, 65535, 65536, CHUNK_LENGTH, noise.len()] {
            let stream = check(&mut encoder, &noise[..length]);
            assert_eq!(stream.len(), maximum_encoded_length(length));
        }
        let stream = check(&mut encoder, &noise[..CHUNK_LENGTH + 1]);
        assert!(stream.len() <= maximum_encoded_length(CHUNK_LENGTH + 1));
        assert_eq!(maximum_encoded_length(0), 5);
    }

    #[test]
    fn stored_chunk_replaces_several_blocks() {
        // A first block of small bytes with the fixed codes saves fewer bits than the start of a
        // second stored block needs.
        let mut encoder = Encoder::new();
        let mut random = Random::new(10);
        let mut blocks = Vec::new();
        let mut replaced_count = 0;
        for _ in 0..500 {
            let mut input = random.bytes(256, 140);
            input.extend(random.bytes(300, 200).iter().map(|byte| 255 - byte));
            let stream = check(&mut encoder, &input);

            encoder.splitter.split(&input, &encoder.tokens, &mut blocks);
            let block_count = blocks.len();
            store_incompressible_data(&mut blocks, input.len(), 0);
            if block_count > 1 && blocks.len() == 1 {
                assert_eq!(blocks[0].coding.kind, BlockKind::Stored);
                assert_eq!(blocks[0].data, 0..input.len());
                assert_eq!(stream.len(), maximum_encoded_length(input.len()));
                replaced_count += 1;
            }
        }
        assert!(replaced_count > 0, "no input reaches the replacement");
    }

    #[test]
    fn noise_with_a_few_runs() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(9);
        for round in 0..800 {
            let length = 200 + random.below(1200);
            let mut input = random.bytes(length, 256);
            // The runs of every second input are close to the start.
            let area = if round % 2 == 0 { 100 } else { length - 12 };
            for _ in 0..1 + random.below(3) {
                let start = random.below(area);
                let end = start + 4 + random.below(8);
                let byte = input[start];
                input[start..end].fill(byte);
            }
            check(&mut encoder, &input);
        }
    }

    #[test]
    fn reused_encoder_gives_the_stream_of_a_new_one() {
        let mut encoder = Encoder::new();
        let mut random = Random::new(7);
        for length in [30000, 10, 0, 768, 18816, 1, 270000, 5000] {
            let input = structured_data(&mut random, length);
            assert_eq!(
                check(&mut encoder, &input),
                check(&mut Encoder::new(), &input)
            );
        }
    }

    #[test]
    fn output_too_small() {
        let mut encoder = Encoder::new();
        let input = Random::new(8).bytes(300, 30);
        let length = check(&mut encoder, &input).len();
        for size in 0..length {
            assert_eq!(
                encoder.encode(&input, &mut vec![0; size]),
                Err(EncodeError::OutputTooSmall)
            );
        }
        assert_eq!(
            encoder.encode(&[], &mut [0]),
            Err(EncodeError::OutputTooSmall)
        );
    }
}
