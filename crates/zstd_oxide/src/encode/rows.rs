//! The row based hash table of the match finder.

use crate::{endian::prefetch_l1, hash::zstd_hash5};

/// Base 2 logarithm of the entries of a row.
pub(super) const ROW_LOG: u32 = 4;
/// Number of entries of a row. The first tag of a row holds its head and has no position.
pub(super) const ROW_ENTRIES: usize = 1usize << ROW_LOG;
/// Number of low hash bits that form the tag. The bits above select the row.
const ROW_HASH_TAG_BITS: u32 = 8;

/// Mask of a position in a row.
const ROW_MASK: usize = ROW_ENTRIES - 1;
/// Largest base 2 logarithm of the entries, given by the 32 bits of a `RowHash`.
const ENTRIES_LOG_MAX: u32 = u32::BITS - ROW_HASH_TAG_BITS + ROW_LOG;

/// A hash of a `RowTable`: the row in the high bits and the tag in the low bits.
///
/// The row exists in the table that made the hash. The default value selects the first row and is
/// valid for every table.
#[derive(Clone, Copy, Default)]
pub(super) struct RowHash(u32);

impl RowHash {
    /// Returns the row of the hash.
    #[inline(always)]
    fn row(self) -> usize {
        (self.0 >> ROW_HASH_TAG_BITS) as usize
    }

    /// Returns the tag of the hash.
    #[inline(always)]
    fn tag(self) -> u8 {
        self.0 as u8
    }
}

/// A row based hash table of positions.
///
/// Both slices have `1 << row_log` rows. `RowTable::new` checks this and nothing changes it.
pub(super) struct RowTable<'a> {
    positions: &'a mut [[u32; ROW_ENTRIES]],
    tags: &'a mut [[u8; ROW_ENTRIES]],
    row_log: u32,
}

impl<'a> RowTable<'a> {
    /// Uses `positions` and `tags`, which have `1 << entries_log` entries.
    pub(super) fn new(positions: &'a mut [u32], tags: &'a mut [u8], entries_log: u32) -> Self {
        assert!((ROW_LOG..=ENTRIES_LOG_MAX).contains(&entries_log));
        assert!(positions.len() == 1 << entries_log && tags.len() == 1 << entries_log);
        Self {
            positions: positions.as_chunks_mut().0,
            tags: tags.as_chunks_mut().0,
            row_log: entries_log - ROW_LOG,
        }
    }

    /// Returns the hash of the five low bytes of `value`.
    #[inline(always)]
    pub(super) fn hash(&self, value: u64) -> RowHash {
        RowHash(zstd_hash5(value, self.row_log + ROW_HASH_TAG_BITS) as u32)
    }

    /// Returns the entries of the row of `hash` that have its tag, the newest entry first.
    ///
    /// # Safety
    ///
    /// `hash` is the default value or a result of `hash` of this table.
    #[inline(always)]
    pub(super) unsafe fn candidates(&self, hash: RowHash) -> RowCandidates<'_> {
        // SAFETY: The caller got `hash` from this table. A hash has `row_log + ROW_HASH_TAG_BITS`
        // bits, so the row is below `1 << row_log`, the number of rows of both slices.
        let (positions, tags) = unsafe {
            (
                self.positions.get_unchecked(hash.row()),
                self.tags.get_unchecked(hash.row()),
            )
        };
        RowCandidates::new(positions, tags, hash)
    }

    /// Replaces the oldest entry of the row of `hash` with `position`.
    ///
    /// # Safety
    ///
    /// `hash` is the default value or a result of `hash` of this table.
    #[inline(always)]
    pub(super) unsafe fn insert(&mut self, hash: RowHash, position: usize) {
        // SAFETY: The caller got `hash` from this table. A hash has `row_log + ROW_HASH_TAG_BITS`
        // bits, so the row is below `1 << row_log`, the number of rows of both slices.
        let (positions, tags) = unsafe {
            (
                self.positions.get_unchecked_mut(hash.row()),
                self.tags.get_unchecked_mut(hash.row()),
            )
        };
        let mut next = usize::from(tags[0].wrapping_sub(1)) & ROW_MASK;
        if next == 0 {
            next = ROW_MASK;
        }
        tags[0] = next as u8;
        tags[next] = hash.tag();
        positions[next] = position as u32;
    }

    /// Asks the processor to load the row of `hash`.
    #[inline(always)]
    pub(super) fn prefetch(&self, hash: RowHash) {
        prefetch_l1(self.positions.as_ptr().wrapping_add(hash.row()));
        prefetch_l1(self.tags.as_ptr().wrapping_add(hash.row()));
    }

    /// Subtracts `reducer_value` from all positions. Positions below `lowest_position` become 0.
    pub(super) fn reduce_positions(&mut self, reducer_value: u32, lowest_position: u32) {
        let threshold = reducer_value.saturating_add(lowest_position);
        for position in self.positions.as_flattened_mut() {
            *position = if *position < threshold {
                0
            } else {
                *position - reducer_value
            };
        }
    }
}

/// A filled row based hash table that nothing changes.
#[derive(Clone, Copy)]
pub(super) struct FilledRowTable<'a> {
    positions: &'a [[u32; ROW_ENTRIES]],
    tags: &'a [[u8; ROW_ENTRIES]],
    row_log: u32,
}

impl<'a> FilledRowTable<'a> {
    /// Uses the slices of a filled `RowTable` with `1 << entries_log` entries.
    pub(super) const fn new(positions: &'a [u32], tags: &'a [u8], entries_log: u32) -> Self {
        Self {
            positions: positions.as_chunks().0,
            tags: tags.as_chunks().0,
            row_log: entries_log - ROW_LOG,
        }
    }

    /// Returns the entries that have the hash of the five low bytes of `value`, the newest first.
    pub(super) fn candidates(&self, value: u64) -> RowCandidates<'a> {
        let hash = RowHash(zstd_hash5(value, self.row_log + ROW_HASH_TAG_BITS) as u32);
        RowCandidates::new(&self.positions[hash.row()], &self.tags[hash.row()], hash)
    }
}

/// Iterator over the positions of a row whose tags match.
pub(super) struct RowCandidates<'a> {
    positions: &'a [u32; ROW_ENTRIES],
    head: usize,
    matches: u16,
}

impl<'a> RowCandidates<'a> {
    /// Compares the tags of a row.
    #[inline(always)]
    fn new(positions: &'a [u32; ROW_ENTRIES], tags: &[u8; ROW_ENTRIES], hash: RowHash) -> Self {
        let head = usize::from(tags[0]) & ROW_MASK;
        Self {
            positions,
            head,
            matches: row_match_mask(tags, hash.tag(), head),
        }
    }
}

impl Iterator for RowCandidates<'_> {
    type Item = usize;

    #[inline(always)]
    fn next(&mut self) -> Option<usize> {
        if self.matches == 0 {
            return None;
        }
        let entry = (self.head + self.matches.trailing_zeros() as usize) & ROW_MASK;
        self.matches &= self.matches - 1;
        Some(self.positions[entry] as usize)
    }
}

/// Returns a mask of the entries with `tag`, the newest entry in bit 0.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn row_match_mask(tags: &[u8; ROW_ENTRIES], tag: u8, head: usize) -> u16 {
    use core::arch::x86_64::{
        __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };

    // SAFETY: SSE2 belongs to every x86-64 processor. `tags` is a reference to 16 readable bytes
    // and the load accepts any alignment.
    let matches = unsafe {
        let row = _mm_loadu_si128(tags.as_ptr().cast::<__m128i>());
        _mm_movemask_epi8(_mm_cmpeq_epi8(row, _mm_set1_epi8(tag as i8))) as u16
    };
    (matches & !1).rotate_right(head as u32)
}

/// Returns a mask of the entries with `tag`, the newest entry in bit 0.
#[cfg(not(target_arch = "x86_64"))]
fn row_match_mask(tags: &[u8; ROW_ENTRIES], tag: u8, head: usize) -> u16 {
    let mut mask = 0u16;
    for (entry, &entry_tag) in tags.iter().enumerate().skip(1) {
        mask |= u16::from(entry_tag == tag) << entry;
    }
    mask.rotate_right(head as u32)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    #[test]
    fn match_mask_rotates_from_head_and_skips_the_head_tag() {
        let mut tags = [0u8; ROW_ENTRIES];
        tags[0] = 14;
        tags[1] = 7;
        tags[14] = 7;
        tags[15] = 7;

        let mask = row_match_mask(&tags, 7, 14);

        assert_eq!(mask & 0b1011, 0b1011);
        assert_eq!(mask & (1 << 2), 0);
    }

    fn positions_of(table: &RowTable<'_>, hash: RowHash) -> Vec<usize> {
        // SAFETY: The tests pass a hash of the same table.
        unsafe { table.candidates(hash) }.collect()
    }

    #[test]
    fn candidates_start_with_the_newest_entry() {
        let mut positions = [0u32; 1 << 8];
        let mut tags = [0u8; 1 << 8];
        let mut table = RowTable::new(&mut positions, &mut tags, 8);
        let (first, second) = (table.hash(0x11), table.hash(0x22));
        assert!(first.tag() != second.tag());
        for position in 1..=20 {
            // SAFETY: The hash is one of the same table.
            unsafe { table.insert(first, position) };
        }
        // SAFETY: The hash is one of the same table.
        unsafe { table.insert(second, 21) };

        let expected = if first.row() == second.row() { 7 } else { 6 };
        assert_eq!(
            positions_of(&table, first),
            (expected..=20).rev().collect::<Vec<_>>()
        );
        assert_eq!(positions_of(&table, second), [21]);
    }

    #[test]
    fn every_hash_selects_a_row_of_the_table() {
        let mut positions = [0u32; 1 << 6];
        let mut tags = [0u8; 1 << 6];
        let table = RowTable::new(&mut positions, &mut tags, 6);

        let mut value = 1u64;
        for _ in 0..10_000 {
            value = value.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            assert!(table.hash(value).row() < 4);
        }
        assert!(table.hash(u64::MAX).row() < 4);
    }

    #[test]
    #[should_panic]
    fn tables_with_fewer_tags_than_positions_are_rejected() {
        RowTable::new(&mut [0; 4 * ROW_ENTRIES], &mut [0; 2 * ROW_ENTRIES], 6);
    }

    #[test]
    fn reduced_positions_keep_their_distance() {
        let mut positions = [0u32; ROW_ENTRIES];
        positions[..4].copy_from_slice(&[3, 101, 102, 200]);
        let mut tags = [0u8; ROW_ENTRIES];

        RowTable::new(&mut positions, &mut tags, ROW_LOG).reduce_positions(100, 2);

        assert_eq!(positions[..4], [0, 0, 2, 100]);
    }
}
