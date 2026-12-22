//! Search for earlier occurrences with hash chains.
//!
//! A table holds the last position of each hash of four bytes. The links lead from there to the
//! earlier positions of the same hash. A second table holds the last position of each hash of
//! three bytes.
//!
//! The positions of a new text start far behind those of the text before. Every entry of an
//! earlier text has a distance above the limit, and the tables need no reset between two texts.

use alloc::{boxed::Box, vec};
use core::mem;

use crate::format::{MAXIMUM_DISTANCE, MAXIMUM_MATCH_LENGTH, MINIMUM_MATCH_LENGTH};

/// Number of bits of an index into the table of the four byte hashes.
const FOUR_BYTE_HASH_BITS: u32 = 16;

/// Number of bits of an index into the table of the three byte hashes.
const THREE_BYTE_HASH_BITS: u32 = 14;

/// Multiplier of the hashes, close to 2^32 divided by the golden ratio.
const HASH_MULTIPLIER: u32 = 0x9E37_79B1;

/// Largest distance of a match of three bytes. Three literals are cheaper than a farther match.
const MAXIMUM_SHORT_MATCH_DISTANCE: usize = 1024;

/// First position after the tables are empty. The empty entry 0 is out of reach.
const FIRST_POSITION: u32 = MAXIMUM_DISTANCE as u32 + 1;

/// Earlier occurrence of the bytes at a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Match {
    /// Number of equal bytes, at most 258.
    pub(crate) length: usize,
    /// Number of bytes back to the occurrence, at most 32768.
    pub(crate) distance: usize,
}

/// Last positions of the hashes of the bytes at a position.
struct Candidates {
    /// Distance to the last position of the four byte hash.
    four_byte_distance: usize,
    /// Distance to the last position of the three byte hash.
    three_byte_distance: usize,
    /// True when the position continues a run of one byte.
    continues_run: bool,
}

/// Finds matches in texts that arrive in chunks.
pub(crate) struct MatchFinder {
    /// Last position of each hash of four bytes.
    four_byte_heads: Box<[u32; 1 << FOUR_BYTE_HASH_BITS]>,
    /// Last position of each hash of three bytes.
    three_byte_heads: Box<[u32; 1 << THREE_BYTE_HASH_BITS]>,
    /// Distance from each position of the window to the position before it in its chain.
    links: Box<[u16; MAXIMUM_DISTANCE]>,
    /// Position of the first byte of the present slice.
    base: u32,
    /// Position of the first byte after the present chunk.
    end: u32,
}

impl Default for MatchFinder {
    fn default() -> Self {
        Self {
            four_byte_heads: allocate_table(),
            three_byte_heads: allocate_table(),
            links: allocate_table(),
            base: 0,
            end: FIRST_POSITION,
        }
    }
}

/// Allocates a table of zeros.
fn allocate_table<T: Copy + Default, const SIZE: usize>() -> Box<[T; SIZE]> {
    match vec![T::default(); SIZE].try_into() {
        Ok(table) => table,
        Err(_) => unreachable!("the vector has the size of the table"),
    }
}

impl MatchFinder {
    /// Starts a new text of `length` bytes.
    pub(crate) fn start_text(&mut self, length: usize) {
        self.end = self.end.saturating_add(MAXIMUM_DISTANCE as u32);
        self.reserve_positions(length);
    }

    /// Starts the next chunk of the text. The slices of the following calls hold the last
    /// `context` bytes before the chunk and the `length` bytes of the chunk.
    pub(crate) fn start_chunk(&mut self, context: usize, length: usize) {
        self.reserve_positions(length);
        self.base = self.end - context as u32;
        self.end += length as u32;
    }

    /// Empties the tables when `length` bytes exceed the range of the positions.
    fn reserve_positions(&mut self, length: usize) {
        if length > (u32::MAX - self.end) as usize {
            self.four_byte_heads.fill(0);
            self.three_byte_heads.fill(0);
            self.end = FIRST_POSITION;
        }
    }

    /// Adds a position to the tables. The last three positions of a slice have no hash.
    ///
    /// The chains hold only the start of a run of one byte. The other positions of long runs would
    /// use up the search depth.
    #[inline(always)]
    pub(crate) fn insert(&mut self, text: &[u8], index: usize) {
        self.replace_heads(text, index);
    }

    /// Adds a position to the tables and returns the distances to the last positions of its hashes.
    /// A position that continues a run of one byte replaces no entry.
    #[inline(always)]
    fn replace_heads(&mut self, text: &[u8], index: usize) -> Option<Candidates> {
        let bytes = text[index..].first_chunk::<4>()?;
        let word = u32::from_le_bytes(*bytes);
        let position = self.base + index as u32;
        let four_byte_head = &mut self.four_byte_heads
            [(word.wrapping_mul(HASH_MULTIPLIER) >> (32 - FOUR_BYTE_HASH_BITS)) as usize];
        if word == word.rotate_left(8) && index > 0 && text[index - 1] == bytes[0] {
            return Some(Candidates {
                four_byte_distance: (position - *four_byte_head) as usize,
                three_byte_distance: 1,
                continues_run: true,
            });
        }
        let three_byte_head = &mut self.three_byte_heads
            [((word << 8).wrapping_mul(HASH_MULTIPLIER) >> (32 - THREE_BYTE_HASH_BITS)) as usize];
        let four_byte_distance = position - mem::replace(four_byte_head, position);
        let three_byte_distance = position - mem::replace(three_byte_head, position);
        self.links[position as usize % MAXIMUM_DISTANCE] =
            four_byte_distance.min(u32::from(u16::MAX)) as u16;
        Some(Candidates {
            four_byte_distance: four_byte_distance as usize,
            three_byte_distance: three_byte_distance as usize,
            continues_run: false,
        })
    }

    /// Adds a position to the tables and returns its longest match above `minimum_length`, which
    /// is at least 2. The search compares at most `depth` positions of the chain. A match of three
    /// bytes has a distance of at most [`MAXIMUM_SHORT_MATCH_DISTANCE`].
    #[inline(always)]
    pub(crate) fn find(
        &mut self,
        text: &[u8],
        index: usize,
        minimum_length: usize,
        depth: usize,
    ) -> Option<Match> {
        let candidates = self.replace_heads(text, index)?;
        let current = &text[index..text.len().min(index + MAXIMUM_MATCH_LENGTH)];
        let mut best_length = minimum_length;
        let mut best = None;
        if best_length >= current.len() {
            return None;
        }

        let distance = candidates.three_byte_distance;
        if candidates.continues_run {
            let length = extend_match(current, &text[index - distance..]);
            if length > best_length {
                best_length = length;
                best = Some(Match { length, distance });
            }
        } else if best_length < MINIMUM_MATCH_LENGTH
            && distance <= MAXIMUM_SHORT_MATCH_DISTANCE
            && text[index - distance..].first_chunk::<MINIMUM_MATCH_LENGTH>()
                == current.first_chunk()
        {
            best = Some(Match {
                length: MINIMUM_MATCH_LENGTH,
                distance,
            });
        }

        best_length = best_length.max(MINIMUM_MATCH_LENGTH);
        let mut distance = candidates.four_byte_distance;
        for _ in 0..depth {
            if distance > MAXIMUM_DISTANCE || best_length >= current.len() {
                break;
            }
            // A longer match has equal bytes up to the one behind the best length.
            let previous = &text[index - distance..];
            let test_start = best_length - MINIMUM_MATCH_LENGTH;
            if previous[test_start..].first_chunk::<4>() == current[test_start..].first_chunk() {
                let length = extend_match(current, previous);
                if length > best_length {
                    best_length = length;
                    best = Some(Match { length, distance });
                }
            }
            let position = (self.base as usize + index - distance) % MAXIMUM_DISTANCE;
            distance += usize::from(self.links[position]);
        }
        best
    }
}

/// Returns the number of equal bytes at the start of `current` and `previous`, which is not
/// shorter.
#[inline(always)]
fn extend_match(current: &[u8], previous: &[u8]) -> usize {
    let previous = &previous[..current.len()];
    let (current_words, current_tail) = current.as_chunks::<8>();
    let (previous_words, previous_tail) = previous.as_chunks::<8>();
    for (index, (current, previous)) in current_words.iter().zip(previous_words).enumerate() {
        let difference = u64::from_le_bytes(*current) ^ u64::from_le_bytes(*previous);
        if difference != 0 {
            return index * 8 + difference.trailing_zeros() as usize / 8;
        }
    }
    current_words.len() * 8
        + current_tail
            .iter()
            .zip(previous_tail)
            .position(|(current, previous)| current != previous)
            .unwrap_or(current_tail.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_data::{Random, fibonacci_word};

    /// Searches at every position of a text of one chunk and checks each match.
    fn find_all(finder: &mut MatchFinder, text: &[u8]) -> Vec<Option<Match>> {
        finder.start_text(text.len());
        finder.start_chunk(0, text.len());
        (0..text.len())
            .map(|index| {
                let found = finder.find(text, index, 2, 1000);
                if let Some(entry) = found {
                    check(text, index, entry);
                }
                found
            })
            .collect()
    }

    /// Checks that a match is real, inside the limits and as long as possible.
    fn check(text: &[u8], index: usize, entry: Match) {
        let Match { length, distance } = entry;
        assert!((1..=index.min(MAXIMUM_DISTANCE)).contains(&distance));
        assert!((MINIMUM_MATCH_LENGTH..=MAXIMUM_MATCH_LENGTH).contains(&length));
        assert!(index + length <= text.len());
        let equal = text[index..]
            .iter()
            .zip(&text[index - distance..])
            .take(MAXIMUM_MATCH_LENGTH)
            .take_while(|(left, right)| left == right)
            .count();
        assert_eq!(length, equal);
    }

    #[test]
    fn equal_bytes_of_every_length() {
        let text = Random::new(1).bytes(300, 256);
        for length in 0..=40 {
            for equal in 0..=length {
                let mut previous = text.clone();
                previous[equal] ^= 1;
                assert_eq!(extend_match(&text[..length], &previous), equal);
            }
        }
    }

    #[test]
    fn matches_are_real() {
        let mut finder = MatchFinder::default();
        let mut random = Random::new(2);
        for alphabet in [1, 2, 4, 20] {
            for length in (0..40).chain([1000, 40000]) {
                find_all(&mut finder, &random.bytes(length, alphabet));
            }
        }
        find_all(&mut finder, &fibonacci_word(5000));
    }

    #[test]
    fn longest_match_wins() {
        let text = b"abcd-abcdef-abcdefgh-abcde-abcdefgh";
        let found = find_all(&mut MatchFinder::default(), text);
        assert_eq!(
            found[27],
            Some(Match {
                length: 8,
                distance: 15
            })
        );
        // The nearest of equal matches wins.
        assert_eq!(
            found[21],
            Some(Match {
                length: 5,
                distance: 9
            })
        );
    }

    #[test]
    fn runs_have_the_distance_one() {
        let found = find_all(&mut MatchFinder::default(), &[7; 1000]);
        assert_eq!(found[0], None);
        for (index, found) in found.iter().enumerate().take(997).skip(1) {
            let length = (1000 - index).min(MAXIMUM_MATCH_LENGTH);
            assert_eq!(
                *found,
                Some(Match {
                    length,
                    distance: 1
                })
            );
        }
    }

    #[test]
    fn largest_distances() {
        let mut finder = MatchFinder::default();
        for (length, limit) in [
            (20, MAXIMUM_DISTANCE),
            (MINIMUM_MATCH_LENGTH, MAXIMUM_SHORT_MATCH_DISTANCE),
        ] {
            let pattern: Vec<u8> = (100..100 + length as u8).collect();
            for distance in [limit - 1, limit, limit + 1] {
                let mut text = pattern.clone();
                text.resize(distance, 0);
                text.extend_from_slice(&pattern);
                text.extend_from_slice(&[1; 10]);
                let expected = (distance <= limit).then_some(Match { length, distance });
                assert_eq!(find_all(&mut finder, &text)[distance], expected);
            }
        }
    }

    #[test]
    fn matches_across_chunks() {
        let mut finder = MatchFinder::default();
        let mut random = Random::new(3);
        let noise = random.bytes(MAXIMUM_DISTANCE, 256);
        let text = [&[0; 5000], noise.as_slice(), &noise].concat();
        let start = text.len() - noise.len();
        finder.start_text(text.len());
        finder.start_chunk(0, start);
        for index in 0..start {
            finder.insert(&text[..start], index);
        }
        finder.start_chunk(MAXIMUM_DISTANCE, noise.len());
        let text = &text[start - MAXIMUM_DISTANCE..];
        for index in [MAXIMUM_DISTANCE, MAXIMUM_DISTANCE + 1000] {
            assert_eq!(
                finder.find(text, index, 2, 10),
                Some(Match {
                    length: MAXIMUM_MATCH_LENGTH,
                    distance: MAXIMUM_DISTANCE
                })
            );
        }
    }

    #[test]
    fn earlier_texts_have_no_effect() {
        let mut finder = MatchFinder::default();
        let mut random = Random::new(4);
        for length in [30000, 10, 0, 768, 40000, 3, 768, 18816] {
            let text = random.bytes(length, 3);
            let expected = find_all(&mut MatchFinder::default(), &text);
            assert_eq!(find_all(&mut finder, &text), expected);
            assert_eq!(find_all(&mut finder, &text), expected);
        }
    }

    #[test]
    fn end_of_the_position_range() {
        let text = Random::new(5).bytes(5000, 3);
        let expected = find_all(&mut MatchFinder::default(), &text);
        for left in [0, 1, 5000, 32768, 37767, 37768, 37769, 80000] {
            let mut finder = MatchFinder::default();
            find_all(&mut finder, &text);
            finder.end = u32::MAX - left;
            assert_eq!(find_all(&mut finder, &text), expected);
            assert_eq!(find_all(&mut finder, &text), expected);
        }
    }

    #[test]
    fn end_of_the_position_range_inside_a_text() {
        let noise = Random::new(6).bytes(1000, 256);
        let run = [noise[999]; 20];
        let text = [&noise, run.as_slice(), &noise, &noise].concat();
        let mut finder = MatchFinder::default();
        finder.start_text(text.len());
        finder.end = u32::MAX - 1010;
        finder.start_chunk(0, 1000);
        for index in 0..1000 {
            finder.insert(&text[..1000], index);
        }

        // The second chunk exceeds the range. Only its run reaches into the context.
        finder.start_chunk(1000, 1020);
        assert_eq!(finder.end, FIRST_POSITION + 1020);
        let second = &text[..2020];
        let expected = Match {
            length: 20,
            distance: 1,
        };
        assert_eq!(finder.find(second, 1000, 2, 10), Some(expected));
        for index in 1001..2020 {
            if let Some(entry) = finder.find(second, index, 2, 10) {
                check(second, index, entry);
                assert!(index - entry.distance >= 999);
            }
        }

        // The third chunk finds its bytes in the context.
        finder.start_chunk(1000, 1000);
        let expected = Match {
            length: MAXIMUM_MATCH_LENGTH,
            distance: 1000,
        };
        assert_eq!(finder.find(&text[1020..], 1000, 2, 10), Some(expected));
    }
}
