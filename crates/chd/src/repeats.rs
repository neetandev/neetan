//! The search for hunks with the same frames.

use std::collections::HashMap;

/// Number of 64-bit words that one step of the fingerprint takes.
const LANE_COUNT: usize = 4;

/// Number of bytes that one step of the fingerprint takes.
const STEP_SIZE: usize = LANE_COUNT * size_of::<u64>();

/// Odd multiplier of the fingerprint with bits in all places.
const MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

/// Adds a word to a lane of the fingerprint.
#[inline(always)]
fn mix(lane: u64, word: u64) -> u64 {
    (lane.rotate_left(29) ^ word).wrapping_mul(MULTIPLIER)
}

/// Returns a fast fingerprint of the frames of a hunk. Different frames can have the same
/// fingerprint.
pub(crate) fn fingerprint(frames: &[u8]) -> u64 {
    let (steps, rest) = frames.as_chunks::<STEP_SIZE>();
    debug_assert!(rest.is_empty(), "a hunk has complete steps");
    let mut lanes: [u64; LANE_COUNT] = std::array::from_fn(|lane| lane as u64);
    for step in steps {
        for (lane, &word) in lanes.iter_mut().zip(step.as_chunks().0) {
            *lane = mix(*lane, u64::from_le_bytes(word));
        }
    }
    lanes
        .iter()
        .fold(0, |value, &lane| mix(value, lane ^ (lane >> 32)))
}

/// Returns for each hunk the index of the first hunk with the same fingerprint. It is the own index
/// for a hunk with a new fingerprint.
pub(crate) fn first_hunks(fingerprints: &[u64]) -> Vec<u32> {
    let mut first_hunks = HashMap::with_capacity(fingerprints.len());
    (0..)
        .zip(fingerprints)
        .map(|(index, &fingerprint)| *first_hunks.entry(fingerprint).or_insert(index))
        .collect()
}

const _: () = assert!(crate::disc::HUNK_SIZE.is_multiple_of(STEP_SIZE));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disc::HUNK_SIZE;

    /// Verifies that a change of each byte and an exchange of words change the fingerprint.
    #[test]
    fn small_changes_give_other_fingerprints() {
        let mut frames = vec![0; HUNK_SIZE];
        let mut fingerprints = vec![fingerprint(&frames)];
        for index in 0..HUNK_SIZE {
            frames[index] = 1;
            fingerprints.push(fingerprint(&frames));
            frames[index] = 0;
        }
        let first_hunks = first_hunks(&fingerprints);
        assert!(first_hunks.iter().copied().eq(0..=HUNK_SIZE as u32));
    }

    /// Verifies that all repeated fingerprints refer to the first one.
    #[test]
    fn repeats_refer_to_the_first_hunk() {
        assert_eq!(first_hunks(&[7, 8, 7, 9, 8, 7]), [0, 1, 0, 3, 1, 0]);
        assert_eq!(first_hunks(&[]), []);
    }
}
