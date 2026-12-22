//! The scalar 7-Zip decoder with fixed LZMA properties.
//!
//! The buffer, dictionary, bulk, pending-match, and lookahead routines follow `LzmaDec.c`.
//! Slice exhaustion is resumable. An end marker must have the length two. A stream without an
//! end marker ends when the output has its full size and the range code is zero.

use alloc::vec::Vec;

use crate::{
    DecodeProgress, DecodeStatus, Error, ErrorKind, StreamEnd, allocate, dictionary_length,
};

/// The start of the short repeated-match models.
const SHORT_REPEAT: usize = 128;
/// The start of the repeated-length models.
const REPEAT_LENGTH: usize = 384;
/// The start of the match-length models.
const MATCH_LENGTH: usize = 896;
/// The start of the match selection models.
const IS_MATCH: usize = 1408;
/// The start of the distance alignment models.
const ALIGNMENT: usize = 1664;
/// The start of the repeated-match selection models.
const IS_REPEAT: usize = 1680;
/// The start of the first repeated-distance selection models.
const REPEAT_FIRST: usize = 1692;
/// The start of the second repeated-distance selection models.
const REPEAT_SECOND: usize = 1704;
/// The start of the third repeated-distance selection models.
const REPEAT_THIRD: usize = 1716;
/// The start of the distance slot models.
const DISTANCE_SLOT: usize = 1728;
/// The start of the literal models.
const LITERAL: usize = 1984;
/// The number of models for the fixed properties.
const PROBABILITY_COUNT: usize = LITERAL + (768 << 3);
/// The maximum input needed for one symbol, including final normalization.
const REQUIRED_INPUT: usize = 20;
/// The remaining-length value that marks stream completion.
const END_MARKER: usize = 274;
/// The remaining-length value that requests range and model initialization.
const INITIALIZE_STATE: usize = END_MARKER + 2;
/// The first remaining-length value that marks invalid data.
const DATA_ERROR: usize = 512;
/// The initial range code that excludes a repeated match at stream start.
const BAD_REPEAT_CODE: u32 = 0xBFFF_FC00;

/// A decoder that retains history across borrowed input and output slices.
pub struct LzmaDecoder {
    dictionary: Vec<u8>,
    dictionary_position: usize,
    processed_position: u32,
    checked_dictionary_size: u32,
    probabilities: [u16; PROBABILITY_COUNT],
    range: u32,
    code: u32,
    state: usize,
    repeated_distances: [u32; 4],
    remaining_length: usize,
    temporary: [u8; REQUIRED_INPUT],
    temporary_size: usize,
    stream_end: StreamEnd,
}

/// The action when the decoder reaches the dictionary limit of a call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LimitAction {
    /// Request more output space.
    Pause,
    /// Look for an end marker in the next symbol.
    FindMarker,
    /// Check the end of a stream without an end marker.
    Finish,
}

/// The symbol classes returned by `LzmaDec_TryDummy`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Dummy {
    Literal,
    Match,
    Repeat,
}

/// Local range registers and an index into borrowed input.
struct RangeReader<'a> {
    input: &'a [u8],
    position: usize,
    range: u32,
    code: u32,
}

impl RangeReader<'_> {
    /// Normalize within input that the dictionary routine made available.
    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < 1 << 24 {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.input[self.position]);
            self.position += 1;
        }
    }

    /// Decode a bit with the `IF_BIT_0`, `UPDATE_0`, and `UPDATE_1` rules.
    #[inline(always)]
    fn bit(&mut self, probability: &mut u16) -> usize {
        let value = *probability;
        self.normalize();
        let bound = (self.range >> 11) * u32::from(value);
        if self.code < bound {
            self.range = bound;
            *probability = value + ((2048 - value) >> 5);
            0
        } else {
            self.range -= bound;
            self.code -= bound;
            *probability = value - (value >> 5);
            1
        }
    }

    /// Decode one normal bit-tree step.
    #[inline(always)]
    fn tree_step(&mut self, probabilities: &mut [u16], symbol: usize) -> usize {
        (symbol << 1) | self.bit(&mut probabilities[symbol])
    }

    /// Decode the three unrolled steps of a low or middle length.
    #[inline(always)]
    fn tree_three(&mut self, probabilities: &mut [u16]) -> usize {
        let symbol = self.tree_step(probabilities, 1);
        let symbol = self.tree_step(probabilities, symbol);
        self.tree_step(probabilities, symbol)
    }

    /// Decode the six unrolled distance-slot steps.
    #[inline(always)]
    fn tree_six(&mut self, probabilities: &mut [u16]) -> usize {
        let symbol = self.tree_step(probabilities, 1);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        self.tree_step(probabilities, symbol) - 64
    }

    /// Decode the eight unrolled normal-literal steps.
    #[inline(always)]
    fn literal(&mut self, probabilities: &mut [u16]) -> u8 {
        let symbol = self.tree_step(probabilities, 1);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        let symbol = self.tree_step(probabilities, symbol);
        self.tree_step(probabilities, symbol) as u8
    }

    /// Decode one matched-literal step with the reference context mask.
    #[inline(always)]
    fn matched_step(
        &mut self,
        probabilities: &mut [u16],
        symbol: usize,
        match_byte: &mut usize,
        offset: &mut usize,
    ) -> usize {
        *match_byte <<= 1;
        let bit = *offset;
        *offset &= *match_byte;
        let decoded = self.bit(&mut probabilities[*offset + bit + symbol]);
        if decoded == 0 {
            *offset ^= bit;
        }
        (symbol << 1) | decoded
    }

    /// Decode the eight unrolled matched-literal steps.
    #[inline(always)]
    fn matched_literal(&mut self, probabilities: &mut [u16], byte: u8) -> u8 {
        let mut match_byte = usize::from(byte);
        let mut offset = 256;
        let symbol = self.matched_step(probabilities, 1, &mut match_byte, &mut offset);
        let symbol = self.matched_step(probabilities, symbol, &mut match_byte, &mut offset);
        let symbol = self.matched_step(probabilities, symbol, &mut match_byte, &mut offset);
        let symbol = self.matched_step(probabilities, symbol, &mut match_byte, &mut offset);
        let symbol = self.matched_step(probabilities, symbol, &mut match_byte, &mut offset);
        let symbol = self.matched_step(probabilities, symbol, &mut match_byte, &mut offset);
        let symbol = self.matched_step(probabilities, symbol, &mut match_byte, &mut offset);
        self.matched_step(probabilities, symbol, &mut match_byte, &mut offset) as u8
    }

    /// Decode a length with the default scalar 7-Zip branch order.
    #[inline(always)]
    fn length(&mut self, probabilities: &mut [u16], position_state: usize) -> usize {
        if self.bit(&mut probabilities[0]) == 0 {
            self.tree_three(&mut probabilities[position_state..]) - 8
        } else if self.bit(&mut probabilities[8]) == 0 {
            self.tree_three(&mut probabilities[position_state + 8..])
        } else {
            let probabilities = &mut probabilities[256..];
            let mut symbol = 1;
            while symbol < 256 {
                symbol = self.tree_step(probabilities, symbol);
            }
            symbol - 256 + 16
        }
    }

    /// Normalize lookahead registers only when an input byte is available.
    fn normalize_checked(&mut self) -> Option<()> {
        if self.range < 1 << 24 {
            let byte = *self.input.get(self.position)?;
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(byte);
            self.position += 1;
        }
        Some(())
    }

    /// Decode a lookahead bit without changing its probability.
    fn preview_bit(&mut self, probability: u16) -> Option<usize> {
        self.normalize_checked()?;
        let bound = (self.range >> 11) * u32::from(probability);
        if self.code < bound {
            self.range = bound;
            Some(0)
        } else {
            self.range -= bound;
            self.code -= bound;
            Some(1)
        }
    }

    /// Traverse a lookahead tree without changing its models.
    fn preview_tree(&mut self, probabilities: &[u16], limit: usize) -> Option<usize> {
        let mut symbol = 1;
        while symbol < limit {
            symbol = (symbol << 1) | self.preview_bit(probabilities[symbol])?;
        }
        Some(symbol - limit)
    }
}

impl LzmaDecoder {
    /// Create a decoder with a dictionary of 4 KiB through 512 MiB.
    pub fn new(dictionary_size: u32, stream_end: StreamEnd) -> Result<Self, Error> {
        Ok(Self {
            dictionary: allocate(dictionary_length(dictionary_size)?, 0)?,
            dictionary_position: 0,
            processed_position: 0,
            checked_dictionary_size: 0,
            probabilities: [1024; PROBABILITY_COUNT],
            range: u32::MAX,
            code: 0,
            state: 0,
            repeated_distances: [1; 4],
            remaining_length: INITIALIZE_STATE,
            temporary: [0; REQUIRED_INPUT],
            temporary_size: 0,
            stream_end,
        })
    }

    /// Start another stream and retain the allocated dictionary.
    pub fn reset(&mut self, stream_end: StreamEnd) {
        self.dictionary_position = 0;
        self.processed_position = 0;
        self.checked_dictionary_size = 0;
        self.remaining_length = INITIALIZE_STATE;
        self.temporary_size = 0;
        self.stream_end = stream_end;
    }

    /// Decode slices until input, output space, or the stream ends.
    ///
    /// Set `end_of_input` when no bytes follow `input`. Resubmit unconsumed bytes.
    /// A full output slice can require another call, even with final input.
    /// Trailing bytes remain unconsumed. Reset this decoder after an error.
    ///
    /// A stream with [`StreamEnd::OutputSize`] finishes when the output has this size and the range
    /// code is zero. The output slice can be larger than the remaining size. An end marker, a match
    /// past the end, and a nonzero final range code are [`ErrorKind::InvalidData`]. Damaged data,
    /// for example a run of zero bytes, can also finish, and only a comparison of the total
    /// `input_consumed` with the length of the stream detects it.
    pub fn decode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        end_of_input: bool,
    ) -> Result<DecodeProgress, Error> {
        if self.remaining_length >= DATA_ERROR {
            return Err(Error::new(ErrorKind::InvalidState));
        }
        let mut progress = DecodeProgress {
            input_consumed: 0,
            output_written: 0,
            status: DecodeStatus::NeedsInput,
        };
        let result = self.decode_to_buffer(input, output, &mut progress);
        let result = match result {
            Ok(DecodeStatus::NeedsInput) if end_of_input => Err(ErrorKind::TruncatedInput),
            result => result,
        };
        match result {
            Ok(status) => {
                progress.status = status;
                Ok(progress)
            }
            Err(kind) => {
                self.remaining_length = DATA_ERROR;
                Err(Error {
                    kind,
                    input_consumed: progress.input_consumed,
                    output_written: progress.output_written,
                })
            }
        }
    }

    /// Port `LzmaDec_DecodeToBuf`, including dictionary-to-output copies.
    fn decode_to_buffer(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        progress: &mut DecodeProgress,
    ) -> Result<DecodeStatus, ErrorKind> {
        loop {
            if self.dictionary_position == self.dictionary.len() {
                self.dictionary_position = 0;
            }
            let dictionary_start = self.dictionary_position;
            let output_size = output.len() - progress.output_written;
            let dictionary_size = self.dictionary.len() - dictionary_start;
            let (size, action) = match self.stream_end {
                StreamEnd::Marker if output_size > dictionary_size => {
                    (dictionary_size, LimitAction::Pause)
                }
                StreamEnd::Marker => (output_size, LimitAction::FindMarker),
                StreamEnd::OutputSize(remaining) => {
                    let size = output_size.min(dictionary_size);
                    if remaining <= size as u64 {
                        (remaining as usize, LimitAction::Finish)
                    } else {
                        (size, LimitAction::Pause)
                    }
                }
            };
            let mut consumed = 0;
            let result = self.decode_to_dictionary(
                &input[progress.input_consumed..],
                dictionary_start + size,
                action,
                &mut consumed,
            );
            progress.input_consumed += consumed;
            let written = self.dictionary_position - dictionary_start;
            output[progress.output_written..progress.output_written + written]
                .copy_from_slice(&self.dictionary[dictionary_start..self.dictionary_position]);
            progress.output_written += written;
            if let StreamEnd::OutputSize(remaining) = &mut self.stream_end {
                *remaining -= written as u64;
            }
            let status = result?;
            if written == 0 || progress.output_written == output.len() {
                return Ok(status);
            }
        }
    }

    /// Port `LzmaDec_DecodeToDic` with resumable output exhaustion.
    fn decode_to_dictionary(
        &mut self,
        input: &[u8],
        limit: usize,
        action: LimitAction,
        consumed: &mut usize,
    ) -> Result<DecodeStatus, ErrorKind> {
        if self.remaining_length > END_MARKER {
            if self.remaining_length > INITIALIZE_STATE {
                return Err(ErrorKind::InvalidData);
            }
            while self.temporary_size < 5 && *consumed < input.len() {
                self.temporary[self.temporary_size] = input[*consumed];
                self.temporary_size += 1;
                *consumed += 1;
            }
            if self.temporary_size != 0 && self.temporary[0] != 0 {
                return Err(ErrorKind::InvalidData);
            }
            if self.temporary_size < 5 {
                return Ok(DecodeStatus::NeedsInput);
            }
            self.code = u32::from_be_bytes([
                self.temporary[1],
                self.temporary[2],
                self.temporary[3],
                self.temporary[4],
            ]);
            if self.checked_dictionary_size == 0
                && self.processed_position == 0
                && self.code >= BAD_REPEAT_CODE
            {
                return Err(ErrorKind::InvalidData);
            }
            self.range = u32::MAX;
            self.temporary_size = 0;
            if self.remaining_length == INITIALIZE_STATE {
                self.probabilities.fill(1024);
                self.repeated_distances = [1; 4];
                self.state = 0;
            }
            self.remaining_length = 0;
        }
        loop {
            if self.remaining_length == END_MARKER {
                return if self.stream_end == StreamEnd::Marker && self.code == 0 {
                    Ok(DecodeStatus::Finished)
                } else {
                    Err(ErrorKind::InvalidData)
                };
            }
            self.write_remaining(limit);
            let check_end_marker = self.dictionary_position >= limit;
            if check_end_marker {
                match action {
                    LimitAction::FindMarker if self.remaining_length == 0 => {}
                    LimitAction::Pause | LimitAction::FindMarker => {
                        return Ok(DecodeStatus::NeedsOutput);
                    }
                    LimitAction::Finish if self.remaining_length == 0 && self.code == 0 => {
                        return Ok(DecodeStatus::Finished);
                    }
                    LimitAction::Finish => return Err(ErrorKind::InvalidData),
                }
            }
            let available = &input[*consumed..];
            if self.temporary_size == 0 {
                let mut expected_consumed = None;
                let input_limit;
                if available.len() < REQUIRED_INPUT || check_end_marker {
                    let Some((symbol, processed)) = self.try_dummy(available) else {
                        if available.len() >= REQUIRED_INPUT {
                            return Err(ErrorKind::InvalidData);
                        }
                        self.temporary[..available.len()].copy_from_slice(available);
                        self.temporary_size = available.len();
                        *consumed += available.len();
                        return Ok(DecodeStatus::NeedsInput);
                    };
                    if processed > REQUIRED_INPUT {
                        return Err(ErrorKind::InvalidData);
                    }
                    if check_end_marker && symbol != Dummy::Match {
                        self.temporary[..processed].copy_from_slice(&available[..processed]);
                        self.temporary_size = processed;
                        *consumed += processed;
                        return Ok(DecodeStatus::NeedsOutput);
                    }
                    expected_consumed = Some(processed);
                    input_limit = 0;
                } else {
                    input_limit = available.len() - REQUIRED_INPUT;
                }
                let processed = self.decode_real2(available, limit, input_limit);
                if processed > available.len()
                    || expected_consumed.is_some_and(|expected| expected != processed)
                {
                    return Err(ErrorKind::InvalidData);
                }
                *consumed += processed;
                if self.remaining_length >= DATA_ERROR {
                    return Err(ErrorKind::InvalidData);
                }
                continue;
            }
            let buffered = self.temporary_size;
            let ahead = (REQUIRED_INPUT - buffered).min(available.len());
            self.temporary[buffered..buffered + ahead].copy_from_slice(&available[..ahead]);
            let total = buffered + ahead;
            let temporary = self.temporary;
            let mut expected_consumed = None;
            if total < REQUIRED_INPUT || check_end_marker {
                let Some((symbol, processed)) = self.try_dummy(&temporary[..total]) else {
                    if total >= REQUIRED_INPUT {
                        return Err(ErrorKind::InvalidData);
                    }
                    self.temporary_size = total;
                    *consumed += ahead;
                    return Ok(DecodeStatus::NeedsInput);
                };
                if processed < buffered {
                    return Err(ErrorKind::InvalidData);
                }
                if check_end_marker && symbol != Dummy::Match {
                    *consumed += processed - buffered;
                    self.temporary_size = processed;
                    return Ok(DecodeStatus::NeedsOutput);
                }
                expected_consumed = Some(processed);
            }
            let processed = self.decode_real2(&temporary[..total], limit, 0);
            if processed > total
                || processed < buffered
                || expected_consumed.is_some_and(|expected| expected != processed)
            {
                return Err(ErrorKind::InvalidData);
            }
            *consumed += processed - buffered;
            self.temporary_size = 0;
            if self.remaining_length >= DATA_ERROR {
                return Err(ErrorKind::InvalidData);
            }
        }
    }

    /// Port `LzmaDec_WriteRem` for a partially emitted match.
    fn write_remaining(&mut self, limit: usize) {
        let length = self.remaining_length.min(limit - self.dictionary_position);
        if length == 0 {
            return;
        }
        if self.checked_dictionary_size == 0
            && self.dictionary.len() as u32 - self.processed_position <= length as u32
        {
            self.checked_dictionary_size = self.dictionary.len() as u32;
        }
        self.processed_position = self.processed_position.wrapping_add(length as u32);
        self.remaining_length -= length;
        let distance = self.repeated_distances[0] as usize;
        let mut position = self.dictionary_position;
        for _ in 0..length {
            let source = if position < distance {
                self.dictionary.len() - (distance - position)
            } else {
                position - distance
            };
            self.dictionary[position] = self.dictionary[source];
            position += 1;
        }
        self.dictionary_position = position;
    }

    /// Port `LzmaDec_DecodeReal2` and its first-dictionary limit.
    fn decode_real2(&mut self, input: &[u8], mut limit: usize, input_limit: usize) -> usize {
        if self.checked_dictionary_size == 0 {
            let remaining = self.dictionary.len() - self.processed_position as usize;
            limit = limit.min(self.dictionary_position + remaining);
        }
        let consumed = self.decode_real(input, limit, input_limit);
        if self.checked_dictionary_size == 0
            && self.processed_position >= self.dictionary.len() as u32
        {
            self.checked_dictionary_size = self.dictionary.len() as u32;
        }
        consumed
    }

    /// Port `LzmaDec_DecodeReal_3` with local registers and dictionary positions.
    fn decode_real(&mut self, input: &[u8], limit: usize, input_limit: usize) -> usize {
        let probabilities = &mut self.probabilities;
        let dictionary = &mut self.dictionary[..];
        let dictionary_size = dictionary.len();
        let mut dictionary_position = self.dictionary_position;
        let mut processed_position = self.processed_position;
        let checked_dictionary_size = self.checked_dictionary_size;
        let mut state = self.state;
        let mut repeated_distances = self.repeated_distances;
        let mut length = 0;
        let mut reader = RangeReader {
            input,
            position: 0,
            range: self.range,
            code: self.code,
        };
        loop {
            let position_state = ((processed_position & 3) as usize) << 4;
            if reader.bit(&mut probabilities[IS_MATCH + position_state + state]) == 0 {
                let literal_offset = if processed_position != 0 || checked_dictionary_size != 0 {
                    let previous = dictionary[if dictionary_position == 0 {
                        dictionary_size
                    } else {
                        dictionary_position
                    } - 1];
                    LITERAL + usize::from(previous >> 5) * 768
                } else {
                    LITERAL
                };
                processed_position = processed_position.wrapping_add(1);
                let byte;
                if state < 7 {
                    state = if state < 4 { 0 } else { state - 3 };
                    byte = reader.literal(&mut probabilities[literal_offset..]);
                } else {
                    let distance = repeated_distances[0] as usize;
                    let source = if dictionary_position < distance {
                        dictionary_size - (distance - dictionary_position)
                    } else {
                        dictionary_position - distance
                    };
                    state -= if state < 10 { 3 } else { 6 };
                    byte = reader
                        .matched_literal(&mut probabilities[literal_offset..], dictionary[source]);
                }
                dictionary[dictionary_position] = byte;
                dictionary_position += 1;
            } else {
                let mut short_repeat = false;
                let length_offset = if reader.bit(&mut probabilities[IS_REPEAT + state]) == 0 {
                    state += 12;
                    MATCH_LENGTH
                } else {
                    if reader.bit(&mut probabilities[REPEAT_FIRST + state]) == 0 {
                        if reader.bit(&mut probabilities[SHORT_REPEAT + position_state + state])
                            == 0
                        {
                            let distance = repeated_distances[0] as usize;
                            let source = if dictionary_position < distance {
                                dictionary_size - (distance - dictionary_position)
                            } else {
                                dictionary_position - distance
                            };
                            dictionary[dictionary_position] = dictionary[source];
                            dictionary_position += 1;
                            processed_position = processed_position.wrapping_add(1);
                            state = if state < 7 { 9 } else { 11 };
                            short_repeat = true;
                        }
                    } else {
                        let distance;
                        if reader.bit(&mut probabilities[REPEAT_SECOND + state]) == 0 {
                            distance = repeated_distances[1];
                        } else {
                            if reader.bit(&mut probabilities[REPEAT_THIRD + state]) == 0 {
                                distance = repeated_distances[2];
                            } else {
                                distance = repeated_distances[3];
                                repeated_distances[3] = repeated_distances[2];
                            }
                            repeated_distances[2] = repeated_distances[1];
                        }
                        repeated_distances[1] = repeated_distances[0];
                        repeated_distances[0] = distance;
                    }
                    if !short_repeat {
                        state = if state < 7 { 8 } else { 11 };
                    }
                    REPEAT_LENGTH
                };
                if !short_repeat {
                    length = reader.length(&mut probabilities[length_offset..], position_state);
                    if state >= 12 {
                        let slot = reader
                            .tree_six(&mut probabilities[DISTANCE_SLOT + (length.min(3) << 6)..]);
                        let mut distance = slot as u32;
                        if distance >= 4 {
                            let mut direct_bits = (slot >> 1) - 1;
                            distance = 2 | (distance & 1);
                            if slot < 14 {
                                distance <<= direct_bits;
                                let mut multiplier = 1;
                                distance += 1;
                                loop {
                                    if reader.bit(&mut probabilities[distance as usize]) == 0 {
                                        distance += multiplier;
                                        multiplier <<= 1;
                                    } else {
                                        multiplier <<= 1;
                                        distance += multiplier;
                                    }
                                    direct_bits -= 1;
                                    if direct_bits == 0 {
                                        break;
                                    }
                                }
                                distance -= multiplier;
                            } else {
                                direct_bits -= 4;
                                loop {
                                    reader.normalize();
                                    reader.range >>= 1;
                                    reader.code = reader.code.wrapping_sub(reader.range);
                                    let mask = 0_u32.wrapping_sub(reader.code >> 31);
                                    distance = (distance << 1).wrapping_add(mask.wrapping_add(1));
                                    reader.code = reader.code.wrapping_add(reader.range & mask);
                                    direct_bits -= 1;
                                    if direct_bits == 0 {
                                        break;
                                    }
                                }
                                distance <<= 4;
                                let mut index = 1;
                                index += if reader.bit(&mut probabilities[ALIGNMENT + index]) == 0 {
                                    1
                                } else {
                                    2
                                };
                                index += if reader.bit(&mut probabilities[ALIGNMENT + index]) == 0 {
                                    2
                                } else {
                                    4
                                };
                                index += if reader.bit(&mut probabilities[ALIGNMENT + index]) == 0 {
                                    4
                                } else {
                                    8
                                };
                                if reader.bit(&mut probabilities[ALIGNMENT + index]) == 0 {
                                    index -= 8;
                                }
                                distance |= index as u32;
                                if distance == u32::MAX {
                                    length = if length == 0 { END_MARKER } else { DATA_ERROR };
                                    state -= 12;
                                    break;
                                }
                            }
                        }
                        repeated_distances[3] = repeated_distances[2];
                        repeated_distances[2] = repeated_distances[1];
                        repeated_distances[1] = repeated_distances[0];
                        repeated_distances[0] = distance + 1;
                        state = if state < 19 { 7 } else { 10 };
                        if distance
                            >= if checked_dictionary_size == 0 {
                                processed_position
                            } else {
                                checked_dictionary_size
                            }
                        {
                            length += DATA_ERROR + 2;
                            break;
                        }
                    }
                    length += 2;
                    let remaining = limit - dictionary_position;
                    if remaining == 0 {
                        break;
                    }
                    let count = remaining.min(length);
                    let distance = repeated_distances[0] as usize;
                    let mut source = if dictionary_position < distance {
                        dictionary_size - (distance - dictionary_position)
                    } else {
                        dictionary_position - distance
                    };
                    processed_position = processed_position.wrapping_add(count as u32);
                    length -= count;
                    if count <= dictionary_size - source {
                        let destination = dictionary_position;
                        dictionary_position += count;
                        for offset in 0..count {
                            dictionary[destination + offset] = dictionary[source + offset];
                        }
                    } else {
                        for _ in 0..count {
                            dictionary[dictionary_position] = dictionary[source];
                            dictionary_position += 1;
                            source += 1;
                            if source == dictionary_size {
                                source = 0;
                            }
                        }
                    }
                }
            }
            if dictionary_position >= limit || reader.position >= input_limit {
                break;
            }
        }
        reader.normalize();
        self.range = reader.range;
        self.code = reader.code;
        self.remaining_length = length;
        self.dictionary_position = dictionary_position;
        self.processed_position = processed_position;
        self.repeated_distances = repeated_distances;
        self.state = state;
        reader.position
    }

    /// Port `LzmaDec_TryDummy` without dictionary writes or model updates.
    fn try_dummy(&mut self, input: &[u8]) -> Option<(Dummy, usize)> {
        let probabilities = &self.probabilities;
        let mut reader = RangeReader {
            input,
            position: 0,
            range: self.range,
            code: self.code,
        };
        let state = self.state;
        let position_state = ((self.processed_position & 3) as usize) << 4;
        let result;
        if reader.preview_bit(probabilities[IS_MATCH + position_state + state])? == 0 {
            let literal_offset =
                if self.checked_dictionary_size != 0 || self.processed_position != 0 {
                    let previous_position = if self.dictionary_position == 0 {
                        self.dictionary.len()
                    } else {
                        self.dictionary_position
                    } - 1;
                    LITERAL + usize::from(self.dictionary[previous_position] >> 5) * 768
                } else {
                    LITERAL
                };
            let probabilities = &probabilities[literal_offset..];
            if state < 7 {
                reader.preview_tree(probabilities, 256)?;
            } else {
                let distance = self.repeated_distances[0] as usize;
                let source = if self.dictionary_position < distance {
                    self.dictionary.len() - (distance - self.dictionary_position)
                } else {
                    self.dictionary_position - distance
                };
                let mut match_byte = usize::from(self.dictionary[source]);
                let mut offset = 256;
                let mut symbol = 1;
                while symbol < 256 {
                    match_byte <<= 1;
                    let bit = offset;
                    offset &= match_byte;
                    let decoded = reader.preview_bit(probabilities[offset + bit + symbol])?;
                    if decoded == 0 {
                        offset ^= bit;
                    }
                    symbol = (symbol << 1) | decoded;
                }
            }
            result = Dummy::Literal;
        } else {
            let length_offset;
            let mut short_repeat = false;
            if reader.preview_bit(probabilities[IS_REPEAT + state])? == 0 {
                length_offset = MATCH_LENGTH;
                result = Dummy::Match;
            } else {
                result = Dummy::Repeat;
                if reader.preview_bit(probabilities[REPEAT_FIRST + state])? == 0 {
                    short_repeat = reader
                        .preview_bit(probabilities[SHORT_REPEAT + position_state + state])?
                        == 0;
                } else if reader.preview_bit(probabilities[REPEAT_SECOND + state])? != 0 {
                    reader.preview_bit(probabilities[REPEAT_THIRD + state])?;
                }
                length_offset = REPEAT_LENGTH;
            }
            if !short_repeat {
                let length_probabilities = &probabilities[length_offset..];
                let length = if reader.preview_bit(length_probabilities[0])? == 0 {
                    reader.preview_tree(&length_probabilities[position_state..], 8)?
                } else if reader.preview_bit(length_probabilities[8])? == 0 {
                    8 + reader.preview_tree(&length_probabilities[position_state + 8..], 8)?
                } else {
                    16 + reader.preview_tree(&length_probabilities[256..], 256)?
                };
                if result == Dummy::Match {
                    let slot = reader
                        .preview_tree(&probabilities[DISTANCE_SLOT + (length.min(3) << 6)..], 64)?;
                    if slot >= 4 {
                        let mut direct_bits = (slot >> 1) - 1;
                        let offset;
                        if slot < 14 {
                            offset = (2 | (slot & 1)) << direct_bits;
                        } else {
                            direct_bits -= 4;
                            loop {
                                reader.normalize_checked()?;
                                reader.range >>= 1;
                                let mask = ((reader.code.wrapping_sub(reader.range)) >> 31)
                                    .wrapping_sub(1);
                                reader.code = reader.code.wrapping_sub(reader.range & mask);
                                direct_bits -= 1;
                                if direct_bits == 0 {
                                    break;
                                }
                            }
                            offset = ALIGNMENT;
                            direct_bits = 4;
                        }
                        let mut index = 1;
                        let mut multiplier = 1;
                        loop {
                            if reader.preview_bit(probabilities[offset + index])? == 0 {
                                index += multiplier;
                                multiplier <<= 1;
                            } else {
                                multiplier <<= 1;
                                index += multiplier;
                            }
                            direct_bits -= 1;
                            if direct_bits == 0 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        reader.normalize_checked()?;
        Some((result, reader.position))
    }
}

#[cfg(test)]
mod tests {
    //! Checks for decoded output, configuration, and counter wraparound.

    use std::prelude::v1::*;

    use super::*;
    use crate::{
        EndMarker, LzmaEncoder,
        test_data::{fixtures, stress_data},
    };

    /// Check decoded bytes for reference fixtures and varied inputs.
    #[test]
    fn reference_and_varied_inputs() {
        let mut decoder = LzmaDecoder::new(65536, StreamEnd::Marker).unwrap();
        for fixture in fixtures() {
            assert!(fixture.dictionary as usize <= decoder.dictionary.len());
            let mut output = vec![0; fixture.original.len()];
            decoder.reset(StreamEnd::Marker);
            decoder
                .decode(&fixture.compressed, &mut output, true)
                .unwrap();
            assert_eq!(output, fixture.original, "{}", fixture.name);
        }
        let mut encoder = LzmaEncoder::new(65536, EndMarker::Written).unwrap();
        for seed in 1..=100 {
            let original = stress_data(seed, 24000, [3, 15, 255][seed as usize % 3]);
            let mut compressed = vec![0; original.len() * 2 + 1024];
            let length = encoder.encode(&original, &mut compressed).unwrap();
            let mut output = vec![0; original.len()];
            decoder.reset(StreamEnd::Marker);
            decoder
                .decode(&compressed[..length], &mut output, true)
                .unwrap();
            assert_eq!(output, original);
        }
    }

    /// Preserve dictionary state when a pending match crosses the position limit.
    #[test]
    fn processed_position_wraps() {
        let mut decoder = LzmaDecoder::new(4096, StreamEnd::Marker).unwrap();
        decoder.processed_position = u32::MAX;
        decoder.checked_dictionary_size = 4096;
        decoder.dictionary_position = 1;
        decoder.dictionary[0] = 19;
        decoder.repeated_distances[0] = 1;
        decoder.remaining_length = 2;
        decoder.write_remaining(3);
        assert_eq!(decoder.processed_position, 1);
        assert_eq!(decoder.checked_dictionary_size, 4096);
        assert_eq!(decoder.remaining_length, 0);
        assert_eq!(decoder.dictionary_position, 3);
        assert_eq!(&decoder.dictionary[..3], &[19, 19, 19]);
    }

    /// Reject invalid dictionary sizes and allocation overflow.
    #[test]
    fn invalid_history_and_configuration() {
        for dictionary in [0, 4095, 536_870_913, u32::MAX] {
            assert!(matches!(
                LzmaDecoder::new(dictionary, StreamEnd::Marker),
                Err(Error {
                    kind: ErrorKind::InvalidDictionarySize,
                    ..
                })
            ));
        }
        assert!(allocate(usize::MAX, 0_u32).is_err());
    }
}
