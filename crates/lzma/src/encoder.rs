//! The normal 7-Zip encoder for raw LZMA streams.

mod models;
mod optimal;
mod range;

use alloc::vec::Vec;

use models::{Models, Prices, distance_slot};
use range::RangeEncoder;

use crate::{
    EndMarker, Error, ErrorKind, allocate,
    match_finder::{Match, MatchFinder, extend_match},
};

/// The number of positions in the optimal parser.
const OPTIMUM_COUNT: usize = 2048;
/// The initial price for an unreachable path.
const INFINITE_PRICE: u32 = 1 << 30;
/// The path marker for a literal byte.
const LITERAL: u32 = u32::MAX;

/// A path entry in the reference optimal parser.
#[derive(Clone, Copy)]
struct Optimum {
    price: u32,
    length: u32,
    distance: u32,
    extra: u16,
    state: u16,
    repeated_distances: [u32; 4],
}

impl Optimum {
    /// Create an unreachable path entry.
    fn new() -> Self {
        Self {
            price: INFINITE_PRICE,
            length: 0,
            distance: LITERAL,
            extra: 0,
            state: 0,
            repeated_distances: [1; 4],
        }
    }
}

/// A normal-mode LZMA encoder with owned working memory.
///
/// This encoder uses BT4, 32 fast bytes, and a search depth of 32.
/// Each call encodes a complete stream into a borrowed output slice.
pub struct LzmaEncoder {
    match_finder: MatchFinder,
    models: Models,
    prices: Prices,
    range: RangeEncoder,
    end_marker: EndMarker,
    optimum: Vec<Optimum>,
    optimum_current: usize,
    optimum_end: usize,
    matches: [Match; 274],
    match_count: usize,
    available: usize,
    longest_match: usize,
    state: usize,
    repeated_distances: [u32; 4],
    position: usize,
    match_price_count: usize,
    repeat_length_counter: i32,
}

/// Return the state after a literal.
fn literal_state(state: usize) -> usize {
    if state < 4 {
        0
    } else if state < 10 {
        state - 3
    } else {
        state - 6
    }
}

/// Return the state after a normal match.
fn match_state(state: usize) -> usize {
    if state < 7 { 7 } else { 10 }
}

/// Return the state after a repeated match.
fn repeat_state(state: usize) -> usize {
    if state < 7 { 8 } else { 11 }
}

/// Return the state after a one-byte repeated match.
fn short_repeat_state(state: usize) -> usize {
    if state < 7 { 9 } else { 11 }
}

/// Put the selected repeated distance in the first position.
#[inline(always)]
fn select_repeat(distances: [u32; 4], index: usize) -> [u32; 4] {
    match index {
        0 => distances,
        1 => [distances[1], distances[0], distances[2], distances[3]],
        _ => [
            distances[index],
            distances[0],
            distances[1],
            distances[index ^ 1],
        ],
    }
}

/// Return a repeat length of at least two bytes, or zero.
#[inline(always)]
fn match_length(input: &[u8], position: usize, distance: u32, limit: usize) -> usize {
    let distance = distance as usize;
    if distance > position {
        return 0;
    }
    let current = &input[position..position + limit];
    let previous = &input[position - distance..position - distance + limit];
    if current[0] != previous[0] || current[1] != previous[1] {
        return 0;
    }
    extend_match(current, previous, 2)
}

impl LzmaEncoder {
    /// Create an encoder with a dictionary of 4 KiB through 512 MiB.
    pub fn new(dictionary_size: u32, end_marker: EndMarker) -> Result<Self, Error> {
        Ok(Self {
            match_finder: MatchFinder::new(dictionary_size)?,
            models: Models::new(),
            prices: Prices::new(dictionary_size),
            range: RangeEncoder::new(),
            end_marker,
            optimum: allocate(OPTIMUM_COUNT, Optimum::new())?,
            optimum_current: 0,
            optimum_end: 0,
            matches: [Match::default(); 274],
            match_count: 0,
            available: 0,
            longest_match: 0,
            state: 0,
            repeated_distances: [1; 4],
            position: 0,
            match_price_count: 0,
            repeat_length_counter: 64,
        })
    }

    /// Encode a complete raw LZMA stream, including its end marker if the encoder writes one.
    ///
    /// Return the number of output bytes written. Each call starts a new stream.
    /// If output space is insufficient, retry the complete input with a larger slice.
    pub fn encode(&mut self, input: &[u8], output: &mut [u8]) -> Result<usize, Error> {
        self.reset(input.len());
        self.encode_inner(input, output).map_err(|kind| Error {
            kind,
            input_consumed: self.position,
            output_written: self.range.output_position,
        })?;
        Ok(self.range.output_position)
    }

    /// Reset all stream state and retain working memory.
    fn reset(&mut self, input_length: usize) {
        self.match_finder.reset(input_length);
        self.models = Models::new();
        self.range = RangeEncoder::new();
        for optimum in &mut self.optimum {
            optimum.price = INFINITE_PRICE;
        }
        self.optimum_current = 0;
        self.optimum_end = 0;
        self.match_count = 0;
        self.available = 0;
        self.longest_match = 0;
        self.state = 0;
        self.repeated_distances = [1; 4];
        self.position = 0;
        self.match_price_count = 0;
        self.repeat_length_counter = 64;
        self.prices.update_distances(&self.models);
        self.prices.update_lengths(&self.models, false);
        self.prices.update_lengths(&self.models, true);
    }

    /// Read the next matches and extend a threshold-length match.
    fn read_matches(&mut self, input: &[u8]) -> usize {
        let position = self.match_finder.input_position;
        self.available = input.len() - position;
        self.match_count = self.match_finder.find(input, &mut self.matches);
        if self.match_count == 0 {
            return 0;
        }
        let longest = self.matches[self.match_count - 1];
        if longest.length == 32 {
            let limit = self.available.min(273);
            let previous = position - longest.distance as usize - 1;
            extend_match(
                &input[position..position + limit],
                &input[previous..previous + limit],
                32,
            )
        } else {
            longest.length as usize
        }
    }

    /// Encode the first literal, selected paths, and the end of the stream.
    fn encode_inner(&mut self, input: &[u8], output: &mut [u8]) -> Result<(), ErrorKind> {
        if !input.is_empty() {
            self.read_matches(input);
            self.encode_symbol(input, output, 1, LITERAL)?;
            self.position = 1;
        }
        while self.position < input.len() {
            let (length, distance) = if self.optimum_current == self.optimum_end {
                self.get_optimum(input)
            } else {
                let optimum = self.optimum[self.optimum_current];
                self.optimum_current += 1;
                (optimum.length as usize, optimum.distance)
            };
            self.encode_symbol(input, output, length, distance)?;
            self.position += length;
            if self.position == self.match_finder.input_position {
                if self.match_price_count >= 64 {
                    self.prices.update_distances(&self.models);
                    self.prices.update_lengths(&self.models, false);
                    self.match_price_count = 0;
                }
                if self.repeat_length_counter <= 0 {
                    self.prices.update_lengths(&self.models, true);
                    self.repeat_length_counter = 64;
                }
            }
        }
        match self.end_marker {
            EndMarker::Written => self.encode_end_marker(output)?,
            EndMarker::Omitted => {}
        }
        self.range.finish(output)
    }

    /// Encode the end marker, a match with the length two and the largest distance.
    fn encode_end_marker(&mut self, output: &mut [u8]) -> Result<(), ErrorKind> {
        let position_state = self.position & 3;
        self.range.bit(
            output,
            &mut self.models.is_match[self.state][position_state],
            1,
        )?;
        self.range
            .bit(output, &mut self.models.is_repeat[self.state], 0)?;
        self.range
            .length(output, &mut self.models.length, 2, position_state)?;
        self.range.tree(output, &mut self.models.slots[0], 6, 63)?;
        self.range.direct(output, 26, (1 << 26) - 1)?;
        self.range
            .reverse_tree(output, &mut self.models.alignment, 4, 15)
    }

    /// Encode one selected literal or match and update its state.
    fn encode_symbol(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        length: usize,
        distance: u32,
    ) -> Result<(), ErrorKind> {
        let position_state = self.position & 3;
        if distance == LITERAL {
            self.range.bit(
                output,
                &mut self.models.is_match[self.state][position_state],
                0,
            )?;
            let previous = if self.position == 0 {
                0
            } else {
                input[self.position - 1]
            };
            let matched = if self.state < 7 {
                None
            } else {
                Some(input[self.position - self.repeated_distances[0] as usize])
            };
            self.range.literal(
                output,
                &mut self.models.literals[usize::from(previous >> 5) * 768..],
                input[self.position],
                matched,
            )?;
            self.state = literal_state(self.state);
            return Ok(());
        }
        self.range.bit(
            output,
            &mut self.models.is_match[self.state][position_state],
            1,
        )?;
        if distance < 4 {
            self.range
                .bit(output, &mut self.models.is_repeat[self.state], 1)?;
            let index = distance as usize;
            if index == 0 {
                self.range
                    .bit(output, &mut self.models.repeat_first[self.state], 0)?;
                self.range.bit(
                    output,
                    &mut self.models.short_repeat[self.state][position_state],
                    u32::from(length != 1),
                )?;
            } else {
                self.range
                    .bit(output, &mut self.models.repeat_first[self.state], 1)?;
                self.range.bit(
                    output,
                    &mut self.models.repeat_second[self.state],
                    u32::from(index != 1),
                )?;
                if index >= 2 {
                    self.range.bit(
                        output,
                        &mut self.models.repeat_third[self.state],
                        (index - 2) as u32,
                    )?;
                }
                self.repeated_distances = select_repeat(self.repeated_distances, index);
            }
            if length == 1 {
                self.state = short_repeat_state(self.state);
            } else {
                self.range.length(
                    output,
                    &mut self.models.repeat_length,
                    length,
                    position_state,
                )?;
                self.repeat_length_counter -= 1;
                self.state = repeat_state(self.state);
            }
        } else {
            self.range
                .bit(output, &mut self.models.is_repeat[self.state], 0)?;
            let distance = distance - 4;
            self.range
                .length(output, &mut self.models.length, length, position_state)?;
            self.repeated_distances.rotate_right(1);
            self.repeated_distances[0] = distance + 1;
            self.state = match_state(self.state);
            self.match_price_count += 1;
            let slot = distance_slot(distance);
            self.range.tree(
                output,
                &mut self.models.slots[(length - 2).min(3)],
                6,
                slot as u32,
            )?;
            if slot >= 4 {
                let bits = slot / 2 - 1;
                if distance < 128 {
                    let base = (2 | (slot & 1)) << bits;
                    self.range.reverse_tree(
                        output,
                        &mut self.models.distances[base..],
                        bits,
                        distance,
                    )?;
                } else {
                    self.range.direct(output, bits - 4, distance >> 4)?;
                    self.range.reverse_tree(
                        output,
                        &mut self.models.alignment,
                        4,
                        distance & 15,
                    )?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Checks for malformed symbols built with the reference range algorithm.

    use super::*;
    use crate::{DecodeStatus, LzmaDecoder, StreamEnd};

    /// Build an empty stream with a selected marker length and distance.
    fn marker(length: usize, distance: u32) -> Vec<u8> {
        let mut models = Models::new();
        let mut range = RangeEncoder::new();
        let mut output = alloc::vec![0; 128];
        range
            .bit(&mut output, &mut models.is_match[0][0], 1)
            .unwrap();
        range.bit(&mut output, &mut models.is_repeat[0], 0).unwrap();
        range
            .length(&mut output, &mut models.length, length, 0)
            .unwrap();
        let slot = distance_slot(distance);
        range
            .tree(
                &mut output,
                &mut models.slots[(length - 2).min(3)],
                6,
                slot as u32,
            )
            .unwrap();
        if slot >= 14 {
            let bits = slot / 2 - 1;
            range.direct(&mut output, bits - 4, distance >> 4).unwrap();
            range
                .reverse_tree(&mut output, &mut models.alignment, 4, distance & 15)
                .unwrap();
        }
        range.finish(&mut output).unwrap();
        output.truncate(range.output_position);
        output
    }

    /// Require a length-two end marker and a valid final range code.
    #[test]
    fn strict_end_marker() {
        let valid = marker(2, u32::MAX);
        let mut decoder = LzmaDecoder::new(4096, StreamEnd::Marker).unwrap();
        assert_eq!(
            decoder.decode(&valid, &mut [], true).unwrap().status,
            DecodeStatus::Finished
        );
        for length in [3, 9, 10, 17, 18, 273] {
            let invalid = marker(length, u32::MAX);
            decoder.reset(StreamEnd::Marker);
            assert_eq!(
                decoder.decode(&invalid, &mut [], true).unwrap_err().kind,
                ErrorKind::InvalidData
            );
        }
        let mut invalid = valid;
        *invalid.last_mut().unwrap() ^= 1;
        decoder.reset(StreamEnd::Marker);
        assert_eq!(
            decoder.decode(&invalid, &mut [], true).unwrap_err().kind,
            ErrorKind::InvalidData
        );
        decoder.reset(StreamEnd::Marker);
        assert_eq!(
            decoder
                .decode(&marker(2, 0), &mut [0; 2], true)
                .unwrap_err()
                .kind,
            ErrorKind::InvalidData
        );
    }
}
