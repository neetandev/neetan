use super::{
    CompressionParameters,
    rows::{FilledRowTable, ROW_ENTRIES, ROW_LOG, RowHash, RowTable},
    seq::{SeqStore, offbase_is_offset, offbase_to_offset, offset_to_offbase, repcode_to_offbase},
};
use crate::{
    ErrorCode, Result,
    endian::{
        can_read, load_le32, load_le32_unchecked, load_le64, load_le64_unchecked, prefetch_l1,
    },
    hash::highbit32,
};

/// Number of bytes that a hash reads.
const HASH_READ_SIZE: usize = 8;
/// Smallest position after a reduction of the positions.
const ZSTD_WINDOW_START_INDEX: u32 = 2;
/// Log of the number of literals that raise the search step by one.
const K_SEARCH_STRENGTH: usize = 8;
/// Search step that stops the insertion of the skipped positions.
const K_LAZY_SKIPPING_STEP: usize = 8;
/// Distance that skips the insertion of the middle positions.
const ROW_UPDATE_SKIP_THRESHOLD: usize = 384;
/// Number of inserted positions at the start of a long distance.
const ROW_UPDATE_MAX_MATCH_START_POSITIONS: usize = 96;
/// Number of inserted positions at the end of a long distance.
const ROW_UPDATE_MAX_MATCH_END_POSITIONS: usize = 32;
/// Number of cached hashes.
const ROW_HASH_CACHE_SIZE: usize = 8;
/// Mask of an index into the cached hashes.
const ROW_HASH_CACHE_MASK: usize = ROW_HASH_CACHE_SIZE - 1;

/// State of the match finder.
pub(super) struct MatchState<'a> {
    pub(super) c_params: CompressionParameters,
    rows: RowTable<'a>,
    pub(super) loaded_dict_end: usize,
    pub(super) next_to_update: usize,
    pub(super) window_low_limit: usize,
    pub(super) window_dict_limit: usize,
    window_size: usize,
    /// Hashes of `rows`.
    hash_cache: [RowHash; ROW_HASH_CACHE_SIZE],
    lazy_skipping: bool,
}

/// Tables of an attached dictionary.
#[derive(Clone, Copy)]
pub(super) struct DictMatchState<'a> {
    rows: FilledRowTable<'a>,
    pub(super) dict_low_limit: usize,
    pub(super) dict_high_limit: usize,
}

impl<'a> DictMatchState<'a> {
    /// Borrows tables with the hash log of `c_params`.
    pub(super) const fn new(
        c_params: CompressionParameters,
        hash_table: &'a [u32],
        tag_table: &'a [u8],
        dict_low_limit: usize,
        dict_high_limit: usize,
    ) -> Self {
        Self {
            rows: FilledRowTable::new(hash_table, tag_table, c_params.hash_log),
            dict_low_limit,
            dict_high_limit,
        }
    }
}

impl<'a> MatchState<'a> {
    /// Returns a state with empty limits.
    pub(super) fn new(
        c_params: CompressionParameters,
        hash_table: &'a mut [u32],
        tag_table: &'a mut [u8],
    ) -> Self {
        Self {
            c_params,
            rows: RowTable::new(hash_table, tag_table, c_params.hash_log),
            loaded_dict_end: 0,
            next_to_update: 0,
            window_low_limit: 0,
            window_dict_limit: 0,
            window_size: 1usize << c_params.window_log.min(usize::BITS - 1),
            hash_cache: [RowHash::default(); ROW_HASH_CACHE_SIZE],
            lazy_skipping: false,
        }
    }

    /// Sets the limits for a dictionary that ends at `loaded_dict_end`.
    pub(super) fn set_loaded_dict_end(&mut self, loaded_dict_end: usize) {
        self.set_window_limits(loaded_dict_end, 0, loaded_dict_end);
    }

    /// Sets the limits of the window.
    pub(super) fn set_window_limits(
        &mut self,
        loaded_dict_end: usize,
        window_low_limit: usize,
        window_dict_limit: usize,
    ) {
        self.loaded_dict_end = loaded_dict_end;
        self.window_low_limit = window_low_limit;
        self.window_dict_limit = window_dict_limit;
    }

    /// Subtracts `reducer_value` from the positions in the tables.
    pub(super) fn reduce_indices(&mut self, reducer_value: u32) {
        self.rows
            .reduce_positions(reducer_value, ZSTD_WINDOW_START_INDEX);
    }
}

/// Inserts the positions before `end` into the tables.
pub(super) fn fill_row_match_table(ms: &mut MatchState<'_>, base: &[u8], end: usize) -> Result<()> {
    if end > base.len() || end > u32::MAX as usize {
        return Err(ErrorCode::SrcSizeWrong);
    }
    if end <= HASH_READ_SIZE {
        return Ok(());
    }

    row_update(ms, base, end - HASH_READ_SIZE);
    Ok(())
}

/// Finds the sequences of a block and returns the number of last literals.
pub(super) fn compress_block_lazy2_no_dict(
    ms: &mut MatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    rep: &mut [u32; 3],
    base: &[u8],
    src_start: usize,
    src_size: usize,
) -> Result<usize> {
    compress_block_lazy2_no_dict_inner(ms, seq_store, rep, base, src_start, src_size)
}

/// Finds the sequences of a block with a window that has two parts.
pub(super) fn compress_block_lazy2_ext_dict(
    ms: &mut MatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    rep: &mut [u32; 3],
    base: &[u8],
    src_start: usize,
    src_size: usize,
) -> Result<usize> {
    compress_block_lazy_ext_dict_generic(ms, seq_store, rep, base, src_start, src_size, 2)
}

/// Finds the sequences of a block with an attached dictionary.
pub(super) fn compress_block_lazy2_dict_match_state(
    ms: &mut MatchState<'_>,
    dict_match_state: DictMatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    rep: &mut [u32; 3],
    base: &[u8],
    src_start: usize,
    src_size: usize,
) -> Result<usize> {
    compress_block_lazy_dict_match_state_generic(
        ms,
        dict_match_state,
        seq_store,
        rep,
        base,
        src_start,
        src_size,
        2,
    )
}

/// Finds the sequences of a block and returns the number of last literals.
#[allow(clippy::too_many_arguments)]
fn compress_block_lazy2_no_dict_inner(
    ms: &mut MatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    rep: &mut [u32; 3],
    base: &[u8],
    src_start: usize,
    src_size: usize,
) -> Result<usize> {
    let end_index = src_start
        .checked_add(src_size)
        .ok_or(ErrorCode::SrcSizeWrong)?;
    if end_index > base.len() || end_index > u32::MAX as usize {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let search_slack = HASH_READ_SIZE + ROW_HASH_CACHE_SIZE;
    if src_size <= search_slack {
        return Ok(src_size);
    }

    let iend = end_index;
    let ilimit = iend - search_slack;
    let mut ip = src_start;
    let mut anchor = src_start;
    if ip == ms.window_dict_limit && ms.loaded_dict_end == 0 {
        ip += 1;
    }

    let mut offset_1 = rep[0] as usize;
    let mut offset_2 = rep[1] as usize;
    let mut offset_saved1 = 0usize;
    let mut offset_saved2 = 0usize;

    let curr = ip;
    let window_low = lowest_prefix_index(ms, curr);
    let max_rep = curr - window_low;
    if offset_2 > max_rep {
        offset_saved2 = offset_2;
        offset_2 = 0;
    }
    if offset_1 > max_rep {
        offset_saved1 = offset_1;
        offset_1 = 0;
    }

    ms.lazy_skipping = false;
    row_fill_hash_cache_no_dict(ms, base, ms.next_to_update, ilimit);
    while ip < ilimit {
        let mut match_length = 0usize;
        let mut off_base = repcode_to_offbase(1) as usize;
        let mut start = ip + 1;

        // SAFETY: `ip < ilimit` leaves 16 bytes behind `ip`, and `iend <= base.len()`.
        if unsafe { repeats(base, ip + 1, offset_1) } {
            match_length = count(base, ip + 5, ip + 5 - offset_1, iend) + 4;
        }

        let mut offbase_found = usize::MAX;
        let ml2 = row_find_best_match_no_dict(ms, base, ip, iend, &mut offbase_found);
        if ml2 > match_length {
            match_length = ml2;
            start = ip;
            off_base = offbase_found;
        }

        if match_length < 4 {
            let step = ((ip - anchor) >> K_SEARCH_STRENGTH) + 1;
            ip = ip.saturating_add(step);
            ms.lazy_skipping = step > K_LAZY_SKIPPING_STEP;
            continue;
        }

        while ip < ilimit {
            ip += 1;
            // SAFETY: `ip <= ilimit` leaves 16 bytes at `ip`, and `iend <= base.len()`.
            if off_base != 0 && unsafe { repeats(base, ip, offset_1) } {
                let ml_rep = count(base, ip + 4, ip + 4 - offset_1, iend) + 4;
                let gain2 = (ml_rep * 3) as i32;
                let gain1 = (match_length * 3) as i32 - highbit32(off_base as u32) as i32 + 1;
                if ml_rep >= 4 && gain2 > gain1 {
                    match_length = ml_rep;
                    off_base = repcode_to_offbase(1) as usize;
                    start = ip;
                }
            }

            let mut ofb_candidate = usize::MAX;
            let ml2 = row_find_best_match_no_dict(ms, base, ip, iend, &mut ofb_candidate);
            let gain2 = (ml2 * 4) as i32 - highbit32(ofb_candidate as u32) as i32;
            let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 4;
            if ml2 >= 4 && gain2 > gain1 {
                match_length = ml2;
                off_base = ofb_candidate;
                start = ip;
                continue;
            }

            if ip < ilimit {
                ip += 1;
                // SAFETY: `ip <= ilimit` leaves 16 bytes at `ip`, and `iend <= base.len()`.
                if off_base != 0 && unsafe { repeats(base, ip, offset_1) } {
                    let ml_rep = count(base, ip + 4, ip + 4 - offset_1, iend) + 4;
                    let gain2 = (ml_rep * 4) as i32;
                    let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 1;
                    if ml_rep >= 4 && gain2 > gain1 {
                        match_length = ml_rep;
                        off_base = repcode_to_offbase(1) as usize;
                        start = ip;
                    }
                }

                let mut ofb_candidate = usize::MAX;
                let ml2 = row_find_best_match_no_dict(ms, base, ip, iend, &mut ofb_candidate);
                let gain2 = (ml2 * 4) as i32 - highbit32(ofb_candidate as u32) as i32;
                let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 7;
                if ml2 >= 4 && gain2 > gain1 {
                    match_length = ml2;
                    off_base = ofb_candidate;
                    start = ip;
                    continue;
                }
            }
            break;
        }

        if offbase_is_offset(off_base as u32) {
            let offset = offbase_to_offset(off_base as u32) as usize;
            while start > anchor
                && start > offset
                && start - offset > ms.window_low_limit
                && base[start - 1] == base[start - offset - 1]
            {
                start -= 1;
                match_length += 1;
            }
            offset_2 = offset_1;
            offset_1 = offset;
        }

        store_lazy_sequence(
            seq_store,
            base,
            &mut anchor,
            &mut ip,
            start,
            off_base as u32,
            match_length,
        )?;
        after_lazy_match(
            ms,
            seq_store,
            base,
            iend,
            ilimit,
            &mut ip,
            &mut anchor,
            &mut offset_1,
            &mut offset_2,
        )?;
    }

    if offset_saved1 != 0 && offset_1 != 0 {
        offset_saved2 = offset_saved1;
    }
    rep[0] = if offset_1 != 0 {
        offset_1 as u32
    } else {
        offset_saved1 as u32
    };
    rep[1] = if offset_2 != 0 {
        offset_2 as u32
    } else {
        offset_saved2 as u32
    };

    Ok(iend - anchor)
}

/// Finds the sequences of a block and compares the matches of `depth` later positions.
#[allow(clippy::too_many_arguments)]
fn compress_block_lazy_ext_dict_generic(
    ms: &mut MatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    rep: &mut [u32; 3],
    base: &[u8],
    src_start: usize,
    src_size: usize,
    depth: u32,
) -> Result<usize> {
    let end_index = src_start
        .checked_add(src_size)
        .ok_or(ErrorCode::SrcSizeWrong)?;
    if end_index > base.len() || end_index > u32::MAX as usize {
        return Err(ErrorCode::SrcSizeWrong);
    }
    if ms.window_low_limit >= ms.window_dict_limit {
        return compress_block_lazy2_no_dict(ms, seq_store, rep, base, src_start, src_size);
    }

    let search_slack = HASH_READ_SIZE;
    if src_size <= search_slack {
        return Ok(src_size);
    }

    let iend = end_index;
    let ilimit = iend - search_slack;
    let prefix_start_index = ms.window_dict_limit;
    let dict_start_index = ms.window_low_limit;
    let mut ip = src_start;
    let mut anchor = src_start;
    if ip == prefix_start_index {
        ip += 1;
    }

    let mut offset_1 = rep[0] as usize;
    let mut offset_2 = rep[1] as usize;

    ms.lazy_skipping = false;
    while ip < ilimit {
        let mut match_length = 0usize;
        let mut off_base = repcode_to_offbase(1) as usize;
        let mut start = ip + 1;

        if let Some(rep_length) =
            ext_dict_rep_match_length(ms, base, ip + 1, offset_1, iend, prefix_start_index)?
        {
            match_length = rep_length;
            if depth == 0 {
                store_lazy_sequence(
                    seq_store,
                    base,
                    &mut anchor,
                    &mut ip,
                    start,
                    off_base as u32,
                    match_length,
                )?;
                after_lazy_ext_dict_match(
                    ms,
                    seq_store,
                    base,
                    iend,
                    ilimit,
                    prefix_start_index,
                    &mut ip,
                    &mut anchor,
                    &mut offset_1,
                    &mut offset_2,
                )?;
                continue;
            }
        }

        let mut offbase_found = usize::MAX;
        let ml2 = row_find_best_match_ext_dict(ms, base, ip, iend, &mut offbase_found);
        if ml2 > match_length {
            match_length = ml2;
            start = ip;
            off_base = offbase_found;
        }

        if match_length < 4 {
            let step = (ip - anchor) >> K_SEARCH_STRENGTH;
            ip = ip.saturating_add(step + 1);
            ms.lazy_skipping = step > K_LAZY_SKIPPING_STEP;
            continue;
        }

        if depth >= 1 {
            while ip < ilimit {
                ip += 1;
                if off_base != 0
                    && let Some(rep_length) =
                        ext_dict_rep_match_length(ms, base, ip, offset_1, iend, prefix_start_index)?
                {
                    let gain2 = (rep_length * 3) as i32;
                    let gain1 = (match_length * 3) as i32 - highbit32(off_base as u32) as i32 + 1;
                    if rep_length >= 4 && gain2 > gain1 {
                        match_length = rep_length;
                        off_base = repcode_to_offbase(1) as usize;
                        start = ip;
                    }
                }

                let mut ofb_candidate = usize::MAX;
                let ml2 = row_find_best_match_ext_dict(ms, base, ip, iend, &mut ofb_candidate);
                let gain2 = (ml2 * 4) as i32 - highbit32(ofb_candidate as u32) as i32;
                let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 4;
                if ml2 >= 4 && gain2 > gain1 {
                    match_length = ml2;
                    off_base = ofb_candidate;
                    start = ip;
                    continue;
                }

                if depth == 2 && ip < ilimit {
                    ip += 1;
                    if off_base != 0
                        && let Some(rep_length) = ext_dict_rep_match_length(
                            ms,
                            base,
                            ip,
                            offset_1,
                            iend,
                            prefix_start_index,
                        )?
                    {
                        let gain2 = (rep_length * 4) as i32;
                        let gain1 =
                            (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 1;
                        if rep_length >= 4 && gain2 > gain1 {
                            match_length = rep_length;
                            off_base = repcode_to_offbase(1) as usize;
                            start = ip;
                        }
                    }

                    let mut ofb_candidate = usize::MAX;
                    let ml2 = row_find_best_match_ext_dict(ms, base, ip, iend, &mut ofb_candidate);
                    let gain2 = (ml2 * 4) as i32 - highbit32(ofb_candidate as u32) as i32;
                    let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 7;
                    if ml2 >= 4 && gain2 > gain1 {
                        match_length = ml2;
                        off_base = ofb_candidate;
                        start = ip;
                        continue;
                    }
                }
                break;
            }
        }

        if offbase_is_offset(off_base as u32) {
            let offset = offbase_to_offset(off_base as u32) as usize;
            if let Some(mut match_index) = start.checked_sub(offset) {
                let match_start_index = if match_index < prefix_start_index {
                    dict_start_index
                } else {
                    prefix_start_index
                };
                while start > anchor
                    && match_index > match_start_index
                    && base[start - 1] == base[match_index - 1]
                {
                    start -= 1;
                    match_index -= 1;
                    match_length += 1;
                }
            }
            offset_2 = offset_1;
            offset_1 = offset;
        }

        store_lazy_sequence(
            seq_store,
            base,
            &mut anchor,
            &mut ip,
            start,
            off_base as u32,
            match_length,
        )?;
        after_lazy_ext_dict_match(
            ms,
            seq_store,
            base,
            iend,
            ilimit,
            prefix_start_index,
            &mut ip,
            &mut anchor,
            &mut offset_1,
            &mut offset_2,
        )?;
    }

    rep[0] = offset_1 as u32;
    rep[1] = offset_2 as u32;
    Ok(iend - anchor)
}

/// Finds the sequences of a block and compares the matches of `depth` later positions.
#[allow(clippy::too_many_arguments)]
fn compress_block_lazy_dict_match_state_generic(
    ms: &mut MatchState<'_>,
    dict_match_state: DictMatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    rep: &mut [u32; 3],
    base: &[u8],
    src_start: usize,
    src_size: usize,
    depth: u32,
) -> Result<usize> {
    let end_index = src_start
        .checked_add(src_size)
        .ok_or(ErrorCode::SrcSizeWrong)?;
    if end_index > base.len() || end_index > u32::MAX as usize {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let search_slack = HASH_READ_SIZE;
    if src_size <= search_slack {
        return Ok(src_size);
    }

    let iend = end_index;
    let ilimit = iend - search_slack;
    let prefix_lowest_index = ms.window_dict_limit;
    let dict_index_delta = prefix_lowest_index
        .checked_sub(dict_match_state.dict_high_limit)
        .ok_or(ErrorCode::ParameterOutOfBound)?;
    let dict_lowest_index = dict_match_state
        .dict_low_limit
        .checked_add(dict_index_delta)
        .ok_or(ErrorCode::ParameterOutOfBound)?;
    let dict_and_prefix_length = src_start
        .checked_sub(prefix_lowest_index)
        .and_then(|prefix_len| {
            dict_match_state
                .dict_high_limit
                .checked_sub(dict_match_state.dict_low_limit)
                .and_then(|dict_len| prefix_len.checked_add(dict_len))
        })
        .ok_or(ErrorCode::ParameterOutOfBound)?;
    let mut ip = src_start;
    let mut anchor = src_start;
    if dict_and_prefix_length == 0 {
        ip += 1;
    }

    let mut offset_1 = rep[0] as usize;
    let mut offset_2 = rep[1] as usize;

    ms.lazy_skipping = false;
    while ip < ilimit {
        let mut match_length = 0usize;
        let mut off_base = repcode_to_offbase(1) as usize;
        let mut start = ip + 1;

        if let Some(rep_length) = dict_match_state_rep_match_length(
            base,
            ip + 1,
            offset_1,
            iend,
            prefix_lowest_index,
            dict_lowest_index,
        )? {
            match_length = rep_length;
            if depth == 0 {
                store_lazy_sequence(
                    seq_store,
                    base,
                    &mut anchor,
                    &mut ip,
                    start,
                    off_base as u32,
                    match_length,
                )?;
                after_lazy_dict_match_state_match(
                    seq_store,
                    base,
                    iend,
                    ilimit,
                    prefix_lowest_index,
                    dict_lowest_index,
                    &mut ip,
                    &mut anchor,
                    &mut offset_1,
                    &mut offset_2,
                )?;
                continue;
            }
        }

        let mut offbase_found = 999_999_999usize;
        let ml2 = row_find_best_match_dict_match_state(
            ms,
            dict_match_state,
            base,
            ip,
            iend,
            &mut offbase_found,
        )?;
        if ml2 > match_length {
            match_length = ml2;
            start = ip;
            off_base = offbase_found;
        }

        if match_length < 4 {
            let step = ((ip - anchor) >> K_SEARCH_STRENGTH) + 1;
            ip = ip.saturating_add(step);
            ms.lazy_skipping = step > K_LAZY_SKIPPING_STEP;
            continue;
        }

        if depth >= 1 {
            while ip < ilimit {
                ip += 1;
                if off_base != 0
                    && let Some(rep_length) = dict_match_state_rep_match_length(
                        base,
                        ip,
                        offset_1,
                        iend,
                        prefix_lowest_index,
                        dict_lowest_index,
                    )?
                {
                    let gain2 = (rep_length * 3) as i32;
                    let gain1 = (match_length * 3) as i32 - highbit32(off_base as u32) as i32 + 1;
                    if rep_length >= 4 && gain2 > gain1 {
                        match_length = rep_length;
                        off_base = repcode_to_offbase(1) as usize;
                        start = ip;
                    }
                }

                let mut ofb_candidate = 999_999_999usize;
                let ml2 = row_find_best_match_dict_match_state(
                    ms,
                    dict_match_state,
                    base,
                    ip,
                    iend,
                    &mut ofb_candidate,
                )?;
                let gain2 = (ml2 * 4) as i32 - highbit32(ofb_candidate as u32) as i32;
                let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 4;
                if ml2 >= 4 && gain2 > gain1 {
                    match_length = ml2;
                    off_base = ofb_candidate;
                    start = ip;
                    continue;
                }

                if depth == 2 && ip < ilimit {
                    ip += 1;
                    if off_base != 0
                        && let Some(rep_length) = dict_match_state_rep_match_length(
                            base,
                            ip,
                            offset_1,
                            iend,
                            prefix_lowest_index,
                            dict_lowest_index,
                        )?
                    {
                        let gain2 = (rep_length * 4) as i32;
                        let gain1 =
                            (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 1;
                        if rep_length >= 4 && gain2 > gain1 {
                            match_length = rep_length;
                            off_base = repcode_to_offbase(1) as usize;
                            start = ip;
                        }
                    }

                    let mut ofb_candidate = 999_999_999usize;
                    let ml2 = row_find_best_match_dict_match_state(
                        ms,
                        dict_match_state,
                        base,
                        ip,
                        iend,
                        &mut ofb_candidate,
                    )?;
                    let gain2 = (ml2 * 4) as i32 - highbit32(ofb_candidate as u32) as i32;
                    let gain1 = (match_length * 4) as i32 - highbit32(off_base as u32) as i32 + 7;
                    if ml2 >= 4 && gain2 > gain1 {
                        match_length = ml2;
                        off_base = ofb_candidate;
                        start = ip;
                        continue;
                    }
                }
                break;
            }
        }

        if offbase_is_offset(off_base as u32) {
            let offset = offbase_to_offset(off_base as u32) as usize;
            if let Some(mut match_index) = start.checked_sub(offset) {
                let match_start_index = if match_index < prefix_lowest_index {
                    dict_lowest_index
                } else {
                    prefix_lowest_index
                };
                while start > anchor
                    && match_index > match_start_index
                    && base[start - 1] == base[match_index - 1]
                {
                    start -= 1;
                    match_index -= 1;
                    match_length += 1;
                }
            }
            offset_2 = offset_1;
            offset_1 = offset;
        }

        store_lazy_sequence(
            seq_store,
            base,
            &mut anchor,
            &mut ip,
            start,
            off_base as u32,
            match_length,
        )?;
        after_lazy_dict_match_state_match(
            seq_store,
            base,
            iend,
            ilimit,
            prefix_lowest_index,
            dict_lowest_index,
            &mut ip,
            &mut anchor,
            &mut offset_1,
            &mut offset_2,
        )?;
    }

    rep[0] = offset_1 as u32;
    rep[1] = offset_2 as u32;
    Ok(iend - anchor)
}

/// Searches the longest match of `ip` in the prefix.
///
/// Returns its length, and stores its offset in `offset_ptr` when the length is above 3.
#[inline(always)]
fn row_find_best_match_no_dict(
    ms: &mut MatchState<'_>,
    base: &[u8],
    ip: usize,
    i_limit: usize,
    offset_ptr: &mut usize,
) -> usize {
    debug_assert_eq!(ms.c_params.min_match, 5);
    debug_assert_eq!(ms.c_params.search_log, ROW_LOG);
    let base = &base[..i_limit];
    assert!(ip + HASH_READ_SIZE + ROW_HASH_CACHE_SIZE <= i_limit);
    let hash_limit = i_limit - HASH_READ_SIZE - ROW_HASH_CACHE_SIZE;
    let low_limit = ip.saturating_sub(ms.window_size).max(ms.window_dict_limit);

    let hash = if ms.lazy_skipping {
        ms.next_to_update = ip;
        ms.rows.hash(load_le64(base, ip))
    } else {
        // SAFETY: `ip <= hash_limit` and `base` has `hash_limit + 16` bytes.
        unsafe {
            row_update_no_dict_search(ms, base, ip, hash_limit);
            row_next_cached_hash(ms, base, ip)
        }
    };

    let mut match_buffer = [0u32; ROW_ENTRIES];
    let mut num_matches = 0usize;
    // SAFETY: `hash` is a hash of `ms.rows`.
    for match_index in unsafe { ms.rows.candidates(hash) } {
        if match_index < low_limit {
            break;
        }
        if match_index >= ip {
            continue;
        }
        prefetch_l1(base.as_ptr().wrapping_add(match_index));
        match_buffer[num_matches] = match_index as u32;
        num_matches += 1;
    }

    // SAFETY: `hash` is a hash of `ms.rows`.
    unsafe { ms.rows.insert(hash, ip) };
    ms.next_to_update = ip + 1;

    let mut ml = 3usize;
    for &match_index in &match_buffer[..num_matches] {
        let match_index = match_index as usize;
        // SAFETY: The buffer holds positions below `ip`. `ip + ml < i_limit` is true for the first
        // match because `ip <= hash_limit`, and for later matches because the loop ends at a match
        // up to `i_limit`. Both reads end at or before `ip + ml + 1`, and `base` has `i_limit`
        // bytes.
        let same_end = unsafe {
            load_le32_unchecked(base, match_index + ml - 3)
                == load_le32_unchecked(base, ip + ml - 3)
        };
        if same_end {
            let current_ml = count(base, ip, match_index, i_limit);
            if current_ml > ml {
                ml = current_ml;
                *offset_ptr = offset_to_offbase((ip - match_index) as u32) as usize;
                if ip + current_ml == i_limit {
                    break;
                }
            }
        }
    }

    ml
}

/// Searches the longest match of `ip` in the prefix and in the part of the window before it.
fn row_find_best_match_ext_dict(
    ms: &mut MatchState<'_>,
    base: &[u8],
    ip: usize,
    i_limit: usize,
    offset_ptr: &mut usize,
) -> usize {
    let dict_limit = ms.window_dict_limit;
    let low_limit = lowest_match_index(ms, ip);
    if ms.lazy_skipping {
        ms.next_to_update = ip;
    } else {
        row_update(ms, base, ip);
    }
    let hash = ms.rows.hash(load_le64(base, ip));
    let mut nb_attempts = 1usize << ms.c_params.search_log.min(ROW_LOG);
    let mut ml = 3usize;

    // SAFETY: `hash` is a hash of `ms.rows`.
    for match_index in unsafe { ms.rows.candidates(hash) } {
        if nb_attempts == 0 || match_index < low_limit {
            break;
        }
        if match_index >= ip {
            continue;
        }
        nb_attempts -= 1;

        let current_ml = if match_index >= dict_limit {
            if load_le32(base, match_index + ml - 3) == load_le32(base, ip + ml - 3) {
                count(base, ip, match_index, i_limit)
            } else {
                0
            }
        } else if load_le32(base, match_index) == load_le32(base, ip) {
            count_2segments(
                base,
                ip + 4,
                match_index + 4,
                i_limit,
                dict_limit,
                dict_limit,
            ) + 4
        } else {
            0
        };

        if current_ml > ml {
            ml = current_ml;
            *offset_ptr = offset_to_offbase((ip - match_index) as u32) as usize;
            if ip + current_ml == i_limit {
                break;
            }
        }
    }

    // SAFETY: `hash` is a hash of `ms.rows`.
    unsafe { ms.rows.insert(hash, ip) };
    ms.next_to_update = ip + 1;
    ml
}

/// Searches the longest match of `ip` in the prefix and in an attached dictionary.
fn row_find_best_match_dict_match_state(
    ms: &mut MatchState<'_>,
    dict_match_state: DictMatchState<'_>,
    base: &[u8],
    ip: usize,
    i_limit: usize,
    offset_ptr: &mut usize,
) -> Result<usize> {
    let mut ml = row_find_best_match_ext_dict(ms, base, ip, i_limit, offset_ptr);
    if ip + ml == i_limit {
        return Ok(ml);
    }

    let dms_size = dict_match_state.dict_high_limit;
    let dms_index_delta = ms
        .window_dict_limit
        .checked_sub(dms_size)
        .ok_or(ErrorCode::ParameterOutOfBound)?;
    let value = load_le64(base, ip);
    let nb_attempts = 1usize << ms.c_params.search_log.min(ROW_LOG);

    for match_index in dict_match_state.rows.candidates(value).take(nb_attempts) {
        if match_index < dict_match_state.dict_low_limit {
            break;
        }
        let translated_match_index = match_index + dms_index_delta;
        if match_index + 4 > dms_size
            || ip <= translated_match_index
            || load_le32(base, translated_match_index) != load_le32(base, ip)
        {
            continue;
        }
        let current_ml = count_2segments(
            base,
            ip + 4,
            translated_match_index + 4,
            i_limit,
            ms.window_dict_limit,
            ms.window_dict_limit,
        ) + 4;

        if current_ml > ml {
            ml = current_ml;
            *offset_ptr = offset_to_offbase((ip - translated_match_index) as u32) as usize;
            if ip + current_ml == i_limit {
                break;
            }
        }
    }

    Ok(ml)
}

/// Inserts all positions from `next_to_update` up to `target` into the rows.
fn row_update(ms: &mut MatchState<'_>, base: &[u8], target: usize) {
    for idx in ms.next_to_update..target {
        if can_read(base, idx, HASH_READ_SIZE) {
            let hash = ms.rows.hash(load_le64(base, idx));
            // SAFETY: `hash` is a hash of `ms.rows`.
            unsafe { ms.rows.insert(hash, idx) };
        }
    }
    ms.next_to_update = target;
}

/// Inserts the positions up to `target` and skips the middle of a long distance.
///
/// # Safety
///
/// `target <= hash_limit` and `base` has at least `hash_limit + 16` bytes.
#[inline(always)]
unsafe fn row_update_no_dict_search(
    ms: &mut MatchState<'_>,
    base: &[u8],
    target: usize,
    hash_limit: usize,
) {
    let mut idx = ms.next_to_update;

    if target.saturating_sub(idx) > ROW_UPDATE_SKIP_THRESHOLD {
        let bound = idx + ROW_UPDATE_MAX_MATCH_START_POSITIONS;
        while idx < bound {
            // SAFETY: `idx < target <= hash_limit` because the distance is above the 96 positions
            // of this loop. The cached hash is a hash of `ms.rows`.
            unsafe {
                let hash = row_next_cached_hash(ms, base, idx);
                ms.rows.insert(hash, idx);
            }
            idx += 1;
        }
        idx = target - ROW_UPDATE_MAX_MATCH_END_POSITIONS;
        row_fill_hash_cache_no_dict(ms, base, idx, hash_limit);
    }

    while idx < target {
        // SAFETY: `idx < target <= hash_limit`. The cached hash is a hash of `ms.rows`.
        unsafe {
            let hash = row_next_cached_hash(ms, base, idx);
            ms.rows.insert(hash, idx);
        }
        idx += 1;
    }
    ms.next_to_update = target;
}

/// Fills the hash cache from position `start` up to `hash_limit`.
#[inline(always)]
fn row_fill_hash_cache_no_dict(
    ms: &mut MatchState<'_>,
    base: &[u8],
    start: usize,
    hash_limit: usize,
) {
    let limit = start
        .saturating_add(ROW_HASH_CACHE_SIZE)
        .min(hash_limit.saturating_add(1));
    for idx in start..limit {
        let hash = ms.rows.hash(load_le64(base, idx));
        ms.rows.prefetch(hash);
        ms.hash_cache[idx & ROW_HASH_CACHE_MASK] = hash;
    }
}

/// Returns the cached hash of `idx` and caches the hash of a later position in its place.
///
/// The result is a hash of `ms.rows`.
///
/// # Safety
///
/// `base` has at least `idx + 16` bytes.
#[inline(always)]
unsafe fn row_next_cached_hash(ms: &mut MatchState<'_>, base: &[u8], idx: usize) -> RowHash {
    // SAFETY: The caller guarantees 8 bytes at `idx + 8`.
    let value = unsafe { load_le64_unchecked(base, idx + ROW_HASH_CACHE_SIZE) };
    let new_hash = ms.rows.hash(value);
    ms.rows.prefetch(new_hash);
    core::mem::replace(&mut ms.hash_cache[idx & ROW_HASH_CACHE_MASK], new_hash)
}

/// Compares four bytes at `position` with the bytes `offset` before them.
///
/// # Safety
///
/// `base` has at least `position + 4` bytes.
#[inline(always)]
unsafe fn repeats(base: &[u8], position: usize, offset: usize) -> bool {
    offset > 0
        && position >= offset
        // SAFETY: The caller guarantees 4 bytes at `position`, and the other read is before it.
        && unsafe {
            load_le32_unchecked(base, position) == load_le32_unchecked(base, position - offset)
        }
}

/// Stores a sequence and continues behind its match.
#[allow(clippy::too_many_arguments)]
fn store_lazy_sequence(
    seq_store: &mut SeqStore<'_>,
    base: &[u8],
    anchor: &mut usize,
    ip: &mut usize,
    start: usize,
    off_base: u32,
    match_length: usize,
) -> Result<()> {
    seq_store.store_seq(&base[*anchor..start], off_base, match_length)?;
    *ip = start + match_length;
    *anchor = *ip;
    Ok(())
}

/// Stores the matches with the second offset that follow directly.
#[allow(clippy::too_many_arguments)]
fn after_lazy_match(
    ms: &mut MatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    base: &[u8],
    iend: usize,
    ilimit: usize,
    ip: &mut usize,
    anchor: &mut usize,
    offset_1: &mut usize,
    offset_2: &mut usize,
) -> Result<()> {
    if ms.lazy_skipping {
        row_fill_hash_cache_no_dict(ms, base, ms.next_to_update, ilimit);
        ms.lazy_skipping = false;
    }

    while *ip <= ilimit
        && *offset_2 > 0
        && *ip >= *offset_2
        && load_le32(base, *ip) == load_le32(base, *ip - *offset_2)
    {
        let match_length = count(base, *ip + 4, *ip + 4 - *offset_2, iend) + 4;
        core::mem::swap(offset_1, offset_2);
        seq_store.store_seq(&[], repcode_to_offbase(1), match_length)?;
        *ip += match_length;
        *anchor = *ip;
    }
    Ok(())
}

/// Stores the matches with the second offset that follow directly.
#[allow(clippy::too_many_arguments)]
fn after_lazy_ext_dict_match(
    ms: &mut MatchState<'_>,
    seq_store: &mut SeqStore<'_>,
    base: &[u8],
    iend: usize,
    ilimit: usize,
    prefix_start_index: usize,
    ip: &mut usize,
    anchor: &mut usize,
    offset_1: &mut usize,
    offset_2: &mut usize,
) -> Result<()> {
    if ms.lazy_skipping {
        ms.lazy_skipping = false;
    }

    while *ip <= ilimit {
        let Some(match_length) =
            ext_dict_rep_match_length(ms, base, *ip, *offset_2, iend, prefix_start_index)?
        else {
            break;
        };
        core::mem::swap(offset_1, offset_2);
        seq_store.store_seq(&[], repcode_to_offbase(1), match_length)?;
        *ip += match_length;
        *anchor = *ip;
    }
    Ok(())
}

/// Stores the matches with the second offset that follow directly.
#[allow(clippy::too_many_arguments)]
fn after_lazy_dict_match_state_match(
    seq_store: &mut SeqStore<'_>,
    base: &[u8],
    iend: usize,
    ilimit: usize,
    prefix_lowest_index: usize,
    dict_lowest_index: usize,
    ip: &mut usize,
    anchor: &mut usize,
    offset_1: &mut usize,
    offset_2: &mut usize,
) -> Result<()> {
    while *ip <= ilimit {
        let Some(match_length) = dict_match_state_rep_match_length(
            base,
            *ip,
            *offset_2,
            iend,
            prefix_lowest_index,
            dict_lowest_index,
        )?
        else {
            break;
        };
        core::mem::swap(offset_1, offset_2);
        seq_store.store_seq(&[], repcode_to_offbase(1), match_length)?;
        *ip += match_length;
        *anchor = *ip;
    }
    Ok(())
}

/// Returns the length of the match with a repeated offset.
fn ext_dict_rep_match_length(
    ms: &MatchState<'_>,
    base: &[u8],
    current: usize,
    offset: usize,
    iend: usize,
    prefix_start_index: usize,
) -> Result<Option<usize>> {
    if offset == 0 {
        return Ok(None);
    }
    let window_low = lowest_match_index(ms, current);
    if offset > current.saturating_sub(window_low) {
        return Ok(None);
    }
    let Some(rep_index) = current.checked_sub(offset) else {
        return Ok(None);
    };
    if !index_overlap_check(prefix_start_index, rep_index)
        || !can_read(base, rep_index, 4)
        || load_le32(base, rep_index) != load_le32(base, current)
    {
        return Ok(None);
    }
    let match_end = if rep_index < prefix_start_index {
        prefix_start_index
    } else {
        iend
    };
    Ok(Some(
        count_2segments(
            base,
            current + 4,
            rep_index + 4,
            iend,
            match_end,
            prefix_start_index,
        ) + 4,
    ))
}

/// Returns the length of the match with a repeated offset.
fn dict_match_state_rep_match_length(
    base: &[u8],
    current: usize,
    offset: usize,
    iend: usize,
    prefix_lowest_index: usize,
    dict_lowest_index: usize,
) -> Result<Option<usize>> {
    if offset == 0 {
        return Ok(None);
    }
    let Some(rep_index) = current.checked_sub(offset) else {
        return Ok(None);
    };
    if rep_index < dict_lowest_index
        || !index_overlap_check(prefix_lowest_index, rep_index)
        || !can_read(base, rep_index, 4)
        || load_le32(base, rep_index) != load_le32(base, current)
    {
        return Ok(None);
    }
    let match_end = if rep_index < prefix_lowest_index {
        prefix_lowest_index
    } else {
        iend
    };
    Ok(Some(
        count_2segments(
            base,
            current + 4,
            rep_index + 4,
            iend,
            match_end,
            prefix_lowest_index,
        ) + 4,
    ))
}

/// Returns the number of equal bytes at `input` and `matched`, up to `input_limit`.
#[inline(always)]
pub(super) fn count(base: &[u8], input: usize, matched: usize, input_limit: usize) -> usize {
    let current = base.get(input..input_limit).unwrap_or(&[]);
    let earlier = base.get(matched..).unwrap_or(&[]);

    let (current_lanes, _) = current.as_chunks::<HASH_READ_SIZE>();
    let (earlier_lanes, _) = earlier.as_chunks::<HASH_READ_SIZE>();
    let mut matched_len = 0usize;
    for (current_lane, earlier_lane) in current_lanes.iter().zip(earlier_lanes) {
        let difference = u64::from_le_bytes(*current_lane) ^ u64::from_le_bytes(*earlier_lane);
        if difference != 0 {
            return matched_len + (difference.trailing_zeros() / 8) as usize;
        }
        matched_len += HASH_READ_SIZE;
    }

    let tail = current[matched_len..].iter().zip(&earlier[matched_len..]);
    matched_len + tail.take_while(|(left, right)| left == right).count()
}

/// Returns the length of a match that continues at `prefix_start` when it reaches `match_end`.
pub(super) fn count_2segments(
    base: &[u8],
    input: usize,
    matched: usize,
    input_limit: usize,
    match_end: usize,
    prefix_start: usize,
) -> usize {
    let first_limit = input.saturating_add(match_end.saturating_sub(matched));
    let virtual_end = first_limit.min(input_limit);
    let first = count(base, input, matched, virtual_end);
    if matched + first != match_end {
        first
    } else {
        first + count(base, input + first, prefix_start, input_limit)
    }
}

/// Returns whether 4 bytes at `rep_index` do not cross the start of the prefix.
pub(super) fn index_overlap_check(prefix_lowest_index: usize, rep_index: usize) -> bool {
    prefix_lowest_index.wrapping_sub(1).wrapping_sub(rep_index) >= 3
}

/// Returns the smallest match position in the prefix.
fn lowest_prefix_index(ms: &MatchState<'_>, current: usize) -> usize {
    let window_size = 1usize << ms.c_params.window_log.min(usize::BITS - 1);
    if ms.loaded_dict_end != 0 {
        ms.window_low_limit
    } else {
        current
            .saturating_sub(window_size)
            .max(ms.window_dict_limit)
    }
}

/// Returns the smallest match position in the window.
pub(super) fn lowest_match_index(ms: &MatchState<'_>, current: usize) -> usize {
    let window_size = 1usize << ms.c_params.window_log.min(usize::BITS - 1);
    let within_window = current.saturating_sub(window_size).max(ms.window_low_limit);
    if ms.loaded_dict_end != 0 {
        ms.window_low_limit
    } else {
        within_window
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec;

    use super::*;

    fn has_offset_match(store: &SeqStore<'_>) -> bool {
        store.sequences[..store.nb_seq]
            .iter()
            .any(|seq| offbase_is_offset(seq.off_base) && offbase_to_offset(seq.off_base) > 0)
    }

    #[test]
    fn index_overlap_check_matches_reference_underflow_rule() {
        assert!(index_overlap_check(16, 12));
        assert!(!index_overlap_check(16, 13));
        assert!(!index_overlap_check(16, 14));
        assert!(!index_overlap_check(16, 15));
        assert!(index_overlap_check(16, 16));
    }

    #[test]
    fn lazy2_no_dict_finds_repeated_match() {
        let src = b"lazy2 repeated fixture lazy2 repeated fixture lazy2 repeated fixture";
        let params = CompressionParameters::for_level(9, src.len() as u64, 0);
        let mut hash_table = vec![0u32; 1usize << params.hash_log];
        let mut tag_table = vec![0u8; 1usize << params.hash_log];
        let mut sequences = [super::super::seq::SeqDef::default(); 8];
        let mut ll = [0u8; 8];
        let mut ml = [0u8; 8];
        let mut of = [0u8; 8];
        let mut literals = [0u8; 128];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();
        let mut state = MatchState::new(params, &mut hash_table, &mut tag_table);
        let mut rep = super::super::seq::REP_START_VALUE;

        let last_literals =
            compress_block_lazy2_no_dict(&mut state, &mut store, &mut rep, src, 0, src.len())
                .unwrap();
        store
            .store_last_literals(&src[src.len() - last_literals..])
            .unwrap();

        assert!(store.nb_seq > 0);
        assert!(has_offset_match(&store));
    }

    #[test]
    fn lazy2_ext_dict_row_finds_loaded_dictionary_match() {
        let dict = b"lazy2 row dictionary fixture lazy2 row dictionary fixture ";
        let src = b"lazy2 row dictionary fixture lazy2 row dictionary fixture tail";
        let mut base = vec::Vec::new();
        base.extend_from_slice(dict);
        base.extend_from_slice(src);
        let params = CompressionParameters::for_level(9, src.len() as u64, dict.len());
        let mut hash_table = vec![0u32; 1usize << params.hash_log];
        let mut tag_table = vec![0u8; 1usize << params.hash_log];
        let mut sequences = [super::super::seq::SeqDef::default(); 8];
        let mut ll = [0u8; 8];
        let mut ml = [0u8; 8];
        let mut of = [0u8; 8];
        let mut literals = [0u8; 128];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();
        let mut state = MatchState::new(params, &mut hash_table, &mut tag_table);
        state.set_loaded_dict_end(dict.len());
        fill_row_match_table(&mut state, &base, dict.len()).unwrap();
        let mut rep = super::super::seq::REP_START_VALUE;

        let last_literals = compress_block_lazy2_ext_dict(
            &mut state,
            &mut store,
            &mut rep,
            &base,
            dict.len(),
            src.len(),
        )
        .unwrap();
        store
            .store_last_literals(&base[dict.len() + src.len() - last_literals..])
            .unwrap();

        assert!(store.nb_seq > 0);
        assert!(has_offset_match(&store));
    }

    #[test]
    fn lazy2_dict_match_state_row_finds_attached_dictionary_match() {
        let dict = b"attached lazy2 row dictionary attached lazy2 row dictionary ";
        let src = b"attached lazy2 row dictionary attached lazy2 row dictionary tail";
        let mut base = vec::Vec::new();
        base.extend_from_slice(dict);
        base.extend_from_slice(src);
        let params = CompressionParameters::for_level(9, src.len() as u64, dict.len());

        let mut dict_hash_table = vec![0u32; 1usize << params.hash_log];
        let mut dict_tag_table = vec![0u8; 1usize << params.hash_log];
        {
            let mut dict_state = MatchState::new(params, &mut dict_hash_table, &mut dict_tag_table);
            dict_state.set_loaded_dict_end(dict.len());
            fill_row_match_table(&mut dict_state, &base[..dict.len()], dict.len()).unwrap();
        }
        let dict_match_state =
            DictMatchState::new(params, &dict_hash_table, &dict_tag_table, 0, dict.len());

        let mut active_hash_table = vec![0u32; 1usize << params.hash_log];
        let mut active_tag_table = vec![0u8; 1usize << params.hash_log];
        let mut sequences = [super::super::seq::SeqDef::default(); 8];
        let mut ll = [0u8; 8];
        let mut ml = [0u8; 8];
        let mut of = [0u8; 8];
        let mut literals = [0u8; 128];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();
        let mut state = MatchState::new(params, &mut active_hash_table, &mut active_tag_table);
        state.set_window_limits(dict.len(), dict.len(), dict.len());
        state.next_to_update = dict.len();
        let mut rep = super::super::seq::REP_START_VALUE;

        let last_literals = compress_block_lazy2_dict_match_state(
            &mut state,
            dict_match_state,
            &mut store,
            &mut rep,
            &base,
            dict.len(),
            src.len(),
        )
        .unwrap();
        store
            .store_last_literals(&base[dict.len() + src.len() - last_literals..])
            .unwrap();

        assert!(store.nb_seq > 0);
        assert!(has_offset_match(&store));
    }
}
