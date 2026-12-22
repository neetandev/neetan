use core::{cmp::min, mem::size_of};

use crate::{ErrorCode, Result, frame::ZSTD_BLOCKSIZE_MAX};

/// Divisor of the split threshold.
const THRESHOLD_PENALTY_RATE: u64 = 16;
/// Smallest dividend of the split threshold.
const THRESHOLD_BASE: u64 = THRESHOLD_PENALTY_RATE - 2;
/// Addition to the dividend at the start of a block.
const THRESHOLD_PENALTY: i32 = 3;
/// Number of bytes in an event.
const HASH_LENGTH: usize = 2;
/// Largest hash log.
const HASHLOG_MAX: usize = 10;
/// Number of event counters.
const HASHTABLE_SIZE: usize = 1 << HASHLOG_MAX;
/// Mask of an index into the event counters.
const HASH_MASK: usize = HASHTABLE_SIZE - 1;
/// Factor of the hash.
const KNUTH: u32 = 0x9E37_79B9;
/// Number of bytes between two possible splits.
const CHUNK_SIZE: usize = 8 << 10;
/// Number of bytes in a sample at the border of a block.
const SEGMENT_SIZE: usize = 512;

/// Number of elements in the workspace.
pub(super) const WORKSPACE_U32: usize = 8208 / size_of::<u32>();

/// Counters of the events in a part of the block.
struct Fingerprint<'a> {
    events: &'a [u32],
    nb_events: usize,
}

/// Counters of the events in a part of the block for a change.
struct FingerprintMut<'a> {
    events: &'a mut [u32],
    nb_events: usize,
}

impl<'a> FingerprintMut<'a> {
    /// Borrows the counters for reading.
    fn as_ref(&self) -> Fingerprint<'_> {
        Fingerprint {
            events: self.events,
            nb_events: self.nb_events,
        }
    }
}

/// Returns the size of the next block. Level 0 compares only the borders.
pub(super) fn split_block(block: &[u8], level: i32, workspace: &mut [u32]) -> Result<usize> {
    if block.len() != ZSTD_BLOCKSIZE_MAX || !(0..=4).contains(&level) {
        return Err(ErrorCode::ParameterOutOfBound);
    }
    if workspace.len() < WORKSPACE_U32 {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }
    if level == 0 {
        return split_block_from_borders(block, workspace);
    }
    split_block_by_chunks(block, level - 1, workspace)
}

/// Splits before the first chunk that differs from the chunks before it.
fn split_block_by_chunks(block: &[u8], level: i32, workspace: &mut [u32]) -> Result<usize> {
    let level = level as usize;
    debug_assert!(level <= 3);
    let sampling_rates = [43usize, 11, 5, 1];
    let hash_logs = [8usize, 9, 10, 10];
    let sampling_rate = sampling_rates[level];
    let hash_log = hash_logs[level];
    let (past_events, rest) = workspace.split_at_mut(HASHTABLE_SIZE);
    let new_events = &mut rest[..HASHTABLE_SIZE];

    past_events.fill(0);
    new_events.fill(0);
    let mut past = FingerprintMut {
        events: past_events,
        nb_events: 0,
    };
    let mut new = FingerprintMut {
        events: new_events,
        nb_events: 0,
    };
    record_fingerprint(&mut past, &block[..CHUNK_SIZE], sampling_rate, hash_log);

    let mut penalty = THRESHOLD_PENALTY;
    let mut pos = CHUNK_SIZE;
    while pos <= ZSTD_BLOCKSIZE_MAX - CHUNK_SIZE {
        record_fingerprint(
            &mut new,
            &block[pos..pos + CHUNK_SIZE],
            sampling_rate,
            hash_log,
        );
        if compare_fingerprints(&past.as_ref(), &new.as_ref(), penalty, hash_log) {
            return Ok(pos);
        }
        merge_events(&mut past, &new);
        if penalty > 0 {
            penalty -= 1;
        }
        pos += CHUNK_SIZE;
    }
    Ok(ZSTD_BLOCKSIZE_MAX)
}

/// Splits by a comparison of the first, the last and the middle bytes.
fn split_block_from_borders(block: &[u8], workspace: &mut [u32]) -> Result<usize> {
    let (past_events, rest) = workspace.split_at_mut(HASHTABLE_SIZE);
    let new_events = &mut rest[..HASHTABLE_SIZE];

    past_events.fill(0);
    new_events.fill(0);
    add_hist(past_events, &block[..SEGMENT_SIZE]);
    add_hist(
        new_events,
        &block[ZSTD_BLOCKSIZE_MAX - SEGMENT_SIZE..ZSTD_BLOCKSIZE_MAX],
    );

    let past = Fingerprint {
        events: past_events,
        nb_events: SEGMENT_SIZE,
    };
    let new = Fingerprint {
        events: new_events,
        nb_events: SEGMENT_SIZE,
    };
    if !compare_fingerprints(&past, &new, 0, 8) {
        return Ok(ZSTD_BLOCKSIZE_MAX);
    }

    let middle_events_start = 512;
    past_events[middle_events_start..middle_events_start + 256].fill(0);
    add_hist(
        &mut past_events[middle_events_start..middle_events_start + 256],
        &block
            [ZSTD_BLOCKSIZE_MAX / 2 - SEGMENT_SIZE / 2..ZSTD_BLOCKSIZE_MAX / 2 + SEGMENT_SIZE / 2],
    );
    let dist_from_begin = fp_distance_slices(
        &past_events[..256],
        &past_events[middle_events_start..middle_events_start + 256],
        SEGMENT_SIZE,
        SEGMENT_SIZE,
    );
    let dist_from_end = fp_distance_slices(
        &new_events[..256],
        &past_events[middle_events_start..middle_events_start + 256],
        SEGMENT_SIZE,
        SEGMENT_SIZE,
    );
    let min_distance = (SEGMENT_SIZE * SEGMENT_SIZE / 3) as u64;
    if dist_from_begin.abs_diff(dist_from_end) < min_distance {
        return Ok(64 * 1024);
    }
    if dist_from_begin > dist_from_end {
        Ok(32 * 1024)
    } else {
        Ok(96 * 1024)
    }
}

/// Returns the counter index of the event at `pos`.
fn hash2(src: &[u8], pos: usize, hash_log: usize) -> usize {
    debug_assert!(hash_log >= 8);
    if hash_log == 8 {
        return usize::from(src[pos]);
    }
    debug_assert!(hash_log <= HASHLOG_MAX);
    let value = u16::from_le_bytes([src[pos], src[pos + 1]]) as u32;
    ((value.wrapping_mul(KNUTH) >> (32 - hash_log)) as usize) & HASH_MASK
}

/// Counts the events of `src`.
fn add_events(
    fingerprint: &mut FingerprintMut<'_>,
    src: &[u8],
    sampling_rate: usize,
    hash_log: usize,
) {
    debug_assert!(src.len() >= HASH_LENGTH);
    let limit = src.len() - HASH_LENGTH + 1;
    let mut n = 0usize;
    while n < limit {
        let hash = hash2(src, n, hash_log);
        fingerprint.events[hash] += 1;
        n += sampling_rate;
    }
    fingerprint.nb_events += limit / sampling_rate;
}

/// Counts the events of `src` from zero.
fn record_fingerprint(
    fingerprint: &mut FingerprintMut<'_>,
    src: &[u8],
    sampling_rate: usize,
    hash_log: usize,
) {
    let count_size = 1usize << hash_log;
    fingerprint.events[..count_size].fill(0);
    fingerprint.nb_events = 0;
    add_events(fingerprint, src, sampling_rate, hash_log);
}

/// Returns the distance of two fingerprints.
fn fp_distance(fp1: &Fingerprint<'_>, fp2: &Fingerprint<'_>, hash_log: usize) -> u64 {
    let mut distance = 0u64;
    for n in 0..(1usize << hash_log) {
        let left = i64::from(fp1.events[n]) * fp2.nb_events as i64;
        let right = i64::from(fp2.events[n]) * fp1.nb_events as i64;
        distance += left.abs_diff(right);
    }
    distance
}

/// Returns the distance of two histograms.
fn fp_distance_slices(
    events1: &[u32],
    events2: &[u32],
    nb_events1: usize,
    nb_events2: usize,
) -> u64 {
    let mut distance = 0u64;
    for (&count1, &count2) in events1.iter().zip(events2) {
        let left = i64::from(count1) * nb_events2 as i64;
        let right = i64::from(count2) * nb_events1 as i64;
        distance += left.abs_diff(right);
    }
    distance
}

/// Returns whether two fingerprints differ enough for a split.
fn compare_fingerprints(
    reference: &Fingerprint<'_>,
    new: &Fingerprint<'_>,
    penalty: i32,
    hash_log: usize,
) -> bool {
    debug_assert!(reference.nb_events > 0);
    debug_assert!(new.nb_events > 0);
    let p50 = reference.nb_events as u64 * new.nb_events as u64;
    let deviation = fp_distance(reference, new, hash_log);
    let threshold = p50 * (THRESHOLD_BASE + penalty as u64) / THRESHOLD_PENALTY_RATE;
    deviation >= threshold
}

/// Adds the counters of `new` to `acc`.
fn merge_events(acc: &mut FingerprintMut<'_>, new: &FingerprintMut<'_>) {
    for n in 0..HASHTABLE_SIZE {
        acc.events[n] += new.events[n];
    }
    acc.nb_events += new.nb_events;
}

/// Counts the bytes of `src`.
fn add_hist(count: &mut [u32], src: &[u8]) {
    for &symbol in src {
        count[usize::from(symbol)] += 1;
    }
}

/// Returns the size of the next block. A block splits only after savings of 3 bytes.
pub(super) fn block_size(
    src: &[u8],
    block_size_max: usize,
    savings: i64,
    workspace: &mut [u32],
) -> Result<usize> {
    /// Split level of the match finder.
    const LAZY2_SPLIT_LEVEL: i32 = 2;
    if src.len() < ZSTD_BLOCKSIZE_MAX || block_size_max < ZSTD_BLOCKSIZE_MAX {
        return Ok(min(src.len(), block_size_max));
    }
    if savings < 3 {
        return Ok(ZSTD_BLOCKSIZE_MAX);
    }
    split_block(&src[..block_size_max], LAZY2_SPLIT_LEVEL, workspace)
}
