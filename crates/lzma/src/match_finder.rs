//! The single-threaded BT4 match finder from 7-Zip.

use alloc::vec::Vec;
use core::cell::Cell;

use crate::{Error, allocate};

/// The size of the two-byte hash table.
const HASH_TWO_SIZE: usize = 1 << 10;
/// The size of the three-byte hash table.
const HASH_THREE_SIZE: usize = 1 << 16;
/// The offset of the four-byte hash table.
const HASH_FOUR_OFFSET: usize = HASH_TWO_SIZE + HASH_THREE_SIZE;

/// Compare bounded words, then return the first unequal byte position.
#[inline(always)]
pub(crate) fn extend_match(current: &[u8], previous: &[u8], length: usize) -> usize {
    let previous = &previous[length..current.len()];
    let current = &current[length..];
    let (current_words, current_tail) = current.as_chunks::<8>();
    let (previous_words, previous_tail) = previous.as_chunks::<8>();
    for (index, (current, previous)) in current_words.iter().zip(previous_words).enumerate() {
        let difference = u64::from_le_bytes(*current) ^ u64::from_le_bytes(*previous);
        if difference != 0 {
            return length + index * 8 + difference.trailing_zeros() as usize / 8;
        }
    }
    length
        + current_words.len() * 8
        + current_tail
            .iter()
            .zip(previous_tail)
            .position(|(current, previous)| current != previous)
            .unwrap_or(current_tail.len())
}

/// A match with a zero-based distance.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(crate) struct Match {
    pub(crate) length: u32,
    pub(crate) distance: u32,
}

/// Hash tables and binary trees for borrowed input.
pub(crate) struct MatchFinder {
    hash: Vec<u32>,
    children: Vec<u32>,
    checksum: [u32; 256],
    hash_mask: u32,
    dictionary_size: u32,
    cyclic_position: usize,
    position: u32,
    pub(crate) input_position: usize,
}

/// Calculate the default BT4 hash mask.
fn hash_mask(size: u32) -> u32 {
    let mut mask = size.saturating_sub(1);
    mask |= mask >> 1;
    mask |= mask >> 2;
    mask |= mask >> 4;
    mask |= mask >> 8;
    mask >>= 1;
    if mask >= 1 << 24 {
        mask >>= 1;
    }
    mask | 0xFFFF
}

impl MatchFinder {
    /// Allocate the reference hash and tree storage.
    pub(crate) fn new(dictionary_size: u32) -> Result<Self, Error> {
        let dictionary_length = crate::dictionary_length(dictionary_size)?;
        let children_length = (dictionary_length + 1)
            .checked_mul(2)
            .ok_or_else(|| Error::new(crate::ErrorKind::AllocationFailed))?;
        let mut checksum = [0; 256];
        for (index, value) in checksum.iter_mut().enumerate() {
            let mut remainder = index as u32;
            for _ in 0..8 {
                remainder = (remainder >> 1) ^ (0xEDB8_8320 & 0_u32.wrapping_sub(remainder & 1));
            }
            *value = remainder;
        }
        Ok(Self {
            hash: allocate(
                hash_mask(dictionary_size) as usize + 1 + HASH_FOUR_OFFSET,
                0,
            )?,
            children: allocate(children_length, 0)?,
            checksum,
            hash_mask: hash_mask(dictionary_size),
            dictionary_size,
            cyclic_position: 1,
            position: 1,
            input_position: 0,
        })
    }

    /// Reset the match finder for the exact input length.
    pub(crate) fn reset(&mut self, input_length: usize) {
        self.hash_mask = hash_mask(
            self.dictionary_size
                .min(u32::try_from(input_length).unwrap_or(u32::MAX)),
        );
        self.hash[..HASH_FOUR_OFFSET + self.hash_mask as usize + 1].fill(0);
        self.cyclic_position = 1;
        self.position = 1;
        self.input_position = 0;
    }

    /// Reduce stored positions after the position counter wraps.
    fn normalize(&mut self) {
        let subtraction = self.position.wrapping_sub(self.dictionary_size + 1);
        for reference in self.hash[..HASH_FOUR_OFFSET + self.hash_mask as usize + 1]
            .iter_mut()
            .chain(self.children.iter_mut())
        {
            *reference = reference.saturating_sub(subtraction);
        }
        self.position = self.position.wrapping_sub(subtraction);
    }

    /// Advance the input and circular tree positions.
    fn advance(&mut self) {
        self.input_position += 1;
        self.cyclic_position += 1;
        if self.cyclic_position == self.dictionary_size as usize + 1 {
            self.cyclic_position = 0;
        }
        self.position = self.position.wrapping_add(1);
        if self.position == 0 {
            self.normalize();
        }
    }

    /// Insert a position and return matches in reference order.
    pub(crate) fn find(&mut self, input: &[u8], matches: &mut [Match; 274]) -> usize {
        let current = self.input_position;
        let limit = (input.len() - current).min(32);
        if limit < 4 {
            self.advance();
            return 0;
        }
        let temporary = self.checksum[usize::from(input[current])] ^ u32::from(input[current + 1]);
        let hash_two = (temporary & 1023) as usize;
        let temporary = temporary ^ (u32::from(input[current + 2]) << 8);
        let hash_three = HASH_TWO_SIZE + (temporary & 65535) as usize;
        let hash_four = HASH_FOUR_OFFSET
            + ((temporary ^ (self.checksum[usize::from(input[current + 3])] << 5)) & self.hash_mask)
                as usize;
        let mut distance_two = self.position - self.hash[hash_two];
        let distance_three = self.position - self.hash[hash_three];
        let candidate = self.hash[hash_four];
        self.hash[hash_two] = self.position;
        self.hash[hash_three] = self.position;
        self.hash[hash_four] = self.position;
        let maximum_distance = self.position.min(self.dictionary_size + 1);
        let mut count = 0;
        let mut maximum_length = 3;
        let mut extend = false;
        if distance_two < maximum_distance
            && input[current - distance_two as usize] == input[current]
        {
            matches[count] = Match {
                length: 2,
                distance: distance_two - 1,
            };
            count += 1;
            if input[current - distance_two as usize + 2] == input[current + 2] {
                extend = true;
            } else if distance_three < maximum_distance
                && input[current - distance_three as usize] == input[current]
            {
                distance_two = distance_three;
                matches[count] = Match {
                    length: 3,
                    distance: distance_three - 1,
                };
                count += 1;
                extend = true;
            }
        } else if distance_three < maximum_distance
            && input[current - distance_three as usize] == input[current]
        {
            distance_two = distance_three;
            matches[count] = Match {
                length: 3,
                distance: distance_three - 1,
            };
            count += 1;
            extend = true;
        }
        if extend {
            while maximum_length < limit
                && input[current + maximum_length]
                    == input[current - distance_two as usize + maximum_length]
            {
                maximum_length += 1;
            }
            matches[count - 1].length = maximum_length as u32;
        }
        if maximum_length == limit {
            if limit == 32 {
                self.skip_tree::<true>(input, candidate, limit);
            } else {
                self.skip_tree::<false>(input, candidate, limit);
            }
        } else {
            count = if limit == 32 {
                self.tree::<true>(input, candidate, limit, maximum_length, matches, count)
            } else {
                self.tree::<false>(input, candidate, limit, maximum_length, matches, count)
            };
        }
        self.advance();
        count
    }

    /// Insert a hash candidate into the bounded binary tree.
    fn tree<const FULL_LIMIT: bool>(
        &mut self,
        input: &[u8],
        mut candidate: u32,
        limit: usize,
        mut maximum_length: usize,
        matches: &mut [Match; 274],
        mut count: usize,
    ) -> usize {
        let limit = if FULL_LIMIT { 32 } else { limit };
        let children = Cell::from_mut(self.children.as_mut_slice()).as_slice_of_cells();
        let mut greater = &children[self.cyclic_position * 2 + 1];
        let mut smaller = &children[self.cyclic_position * 2];
        let mut greater_length = 0;
        let mut smaller_length = 0;
        let minimum_position = self.position.saturating_sub(self.dictionary_size + 1);
        for _ in 0..32 {
            if candidate <= minimum_position {
                break;
            }
            let distance = (self.position - candidate) as usize;
            let pair = if self.cyclic_position >= distance {
                self.cyclic_position - distance
            } else {
                self.dictionary_size as usize + 1 - (distance - self.cyclic_position)
            } * 2;
            let pair = &children[pair..pair + 2];
            let previous_position = self.input_position - distance;
            let previous = &input[previous_position..previous_position + limit];
            let current = &input[self.input_position..self.input_position + limit];
            let mut length = greater_length.min(smaller_length);
            let pair_first = pair[0].get();
            if previous[length] == current[length] {
                length += 1;
                if length != limit && previous[length] == current[length] {
                    length += 1;
                    length = extend_match(current, previous, length);
                }
                if maximum_length < length {
                    maximum_length = length;
                    matches[count] = Match {
                        length: length as u32,
                        distance: distance as u32 - 1,
                    };
                    count += 1;
                    if length == limit {
                        smaller.set(pair_first);
                        greater.set(pair[1].get());
                        return count;
                    }
                }
            }
            if previous[length] < current[length] {
                smaller.set(candidate);
                candidate = pair[1].get();
                smaller = &pair[1];
                smaller_length = length;
            } else {
                greater.set(candidate);
                candidate = pair[0].get();
                greater = &pair[0];
                greater_length = length;
            }
        }
        greater.set(0);
        smaller.set(0);
        count
    }

    /// Insert a candidate with the reference SkipMatchesSpec path.
    #[inline(always)]
    fn skip_tree<const FULL_LIMIT: bool>(
        &mut self,
        input: &[u8],
        mut candidate: u32,
        limit: usize,
    ) {
        let limit = if FULL_LIMIT { 32 } else { limit };
        let children = Cell::from_mut(self.children.as_mut_slice()).as_slice_of_cells();
        let mut greater = &children[self.cyclic_position * 2 + 1];
        let mut smaller = &children[self.cyclic_position * 2];
        let mut greater_length = 0;
        let mut smaller_length = 0;
        let minimum_position = self.position.saturating_sub(self.dictionary_size + 1);
        let current = &input[self.input_position..self.input_position + limit];
        for _ in 0..32 {
            if candidate <= minimum_position {
                break;
            }
            let distance = (self.position - candidate) as usize;
            let pair = if self.cyclic_position >= distance {
                self.cyclic_position - distance
            } else {
                self.dictionary_size as usize + 1 - (distance - self.cyclic_position)
            } * 2;
            let pair = &children[pair..pair + 2];
            let previous_position = self.input_position - distance;
            let previous = &input[previous_position..previous_position + limit];
            let mut length = greater_length.min(smaller_length);
            if previous[length] == current[length] {
                length += 1;
                length = extend_match(current, previous, length);
                if length == limit {
                    smaller.set(pair[0].get());
                    greater.set(pair[1].get());
                    return;
                }
            }
            if previous[length] < current[length] {
                smaller.set(candidate);
                candidate = pair[1].get();
                smaller = &pair[1];
                smaller_length = length;
            } else {
                greater.set(candidate);
                candidate = pair[0].get();
                greater = &pair[0];
                greater_length = length;
            }
        }
        greater.set(0);
        smaller.set(0);
    }

    /// Insert skipped positions with the reference BT4 hash updates.
    #[inline(never)]
    pub(crate) fn skip(&mut self, input: &[u8], count: usize) {
        for _ in 0..count {
            let current = self.input_position;
            let limit = (input.len() - current).min(32);
            if limit >= 4 {
                let bytes = &input[current..current + limit];
                let temporary = self.checksum[usize::from(bytes[0])] ^ u32::from(bytes[1]);
                let hash_two = (temporary & 1023) as usize;
                let temporary = temporary ^ (u32::from(bytes[2]) << 8);
                let hash_three = HASH_TWO_SIZE + (temporary & 65535) as usize;
                let hash_four = HASH_FOUR_OFFSET
                    + ((temporary ^ (self.checksum[usize::from(bytes[3])] << 5)) & self.hash_mask)
                        as usize;
                let candidate = self.hash[hash_four];
                self.hash[hash_two] = self.position;
                self.hash[hash_three] = self.position;
                self.hash[hash_four] = self.position;
                if limit == 32 {
                    self.skip_tree::<true>(input, candidate, limit);
                } else {
                    self.skip_tree::<false>(input, candidate, limit);
                }
            }
            self.advance();
        }
    }
}

#[cfg(test)]
mod tests {
    //! Checks for match comparison and position normalization.

    use super::*;
    use crate::test_data::stress_data;

    /// Check all mismatch positions across word boundaries and unaligned slices.
    #[test]
    fn bounded_word_comparison() {
        let mut current = [0; 88];
        for (index, byte) in current.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(37);
        }
        for alignment in 0..8 {
            for limit in 0..=65 {
                let current = &current[alignment..alignment + limit];
                for start in 0..=limit {
                    assert_eq!(extend_match(current, current, start), limit);
                    for mismatch in start..limit {
                        let mut previous = current.to_vec();
                        previous[mismatch] ^= 0x80;
                        assert_eq!(extend_match(current, &previous, start), mismatch);
                    }
                }
            }
        }
    }

    /// Preserve matches when stored positions approach the 32-bit limit.
    #[test]
    fn normalized_positions_preserve_matches() {
        let input = stress_data(73, 30000, 15);
        let mut original = MatchFinder::new(4096).unwrap();
        let mut shifted = MatchFinder::new(4096).unwrap();
        original.reset(input.len());
        shifted.reset(input.len());
        let mut original_matches = [Match::default(); 274];
        let mut shifted_matches = [Match::default(); 274];
        for position in 0..input.len() {
            if position == 5000 {
                let addition = u32::MAX - shifted.position;
                for reference in shifted.hash.iter_mut().chain(shifted.children.iter_mut()) {
                    if *reference != 0 {
                        *reference += addition;
                    }
                }
                shifted.position += addition;
            }
            let original_count = original.find(&input, &mut original_matches);
            let shifted_count = shifted.find(&input, &mut shifted_matches);
            assert_eq!(
                &original_matches[..original_count],
                &shifted_matches[..shifted_count],
                "position {position}"
            );
        }
    }
}
