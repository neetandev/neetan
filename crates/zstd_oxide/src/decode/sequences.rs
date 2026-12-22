use super::{
    ErrorCode, Result,
    context::{DContext, REP_START_VALUE},
    seq,
    sequence_exec::{LiteralSource, execute_sequence},
    sequence_state::{
        STREAM_ACCUMULATOR_MIN_32, STREAM_ACCUMULATOR_MIN_64, Sequence, SequenceState,
        decode_sequence, init_sequence_state,
    },
};
use crate::endian::prefetch_l1;

/// Number of bytes in a cache line.
const CACHELINE_SIZE: usize = 64;
/// Number of sequences that the prefetching loop decodes ahead of their execution.
const SEQUENCES_AHEAD: usize = 8;

/// Properties of an offset table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OffsetInfo {
    long_offset_share: u32,
    max_nb_additional_bits: u32,
}

/// The way a block decodes its sequences.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SequenceDecodeSelection {
    prefetch: bool,
    long_offsets: bool,
}

/// The tables of the three sequence codes.
#[derive(Clone, Copy)]
struct SequenceTables<'a> {
    literal_length: &'a seq::SeqTable,
    offset: &'a seq::SeqTable,
    match_length: &'a seq::SeqTable,
    long_offsets: bool,
}

impl SequenceTables<'_> {
    /// Decodes the next sequence.
    #[inline(always)]
    fn decode(&self, state: &mut SequenceState<'_>, is_last_seq: bool) -> Result<Sequence> {
        decode_sequence(
            state,
            self.literal_length,
            self.offset,
            self.match_length,
            self.long_offsets,
            is_last_seq,
        )
    }
}

/// Decodes and executes the sequences of a block and copies its last literals.
///
/// Writes to `dst` at `dst_pos` and returns the number of written bytes.
#[allow(clippy::too_many_arguments)]
pub(super) fn decompress_sequences(
    dctx: &mut DContext,
    dst: &mut [u8],
    dst_pos: usize,
    block_size_max: usize,
    literals: LiteralSource<'_>,
    seq_src: &[u8],
    nb_seq: usize,
    dict: &[u8],
) -> Result<usize> {
    let expected_write_size = block_size_max.min(dst.len().saturating_sub(dst_pos));
    let total_history_size = dict
        .len()
        .saturating_add(dst_pos)
        .saturating_add(expected_write_size);
    let selection = select_sequence_decode_loop(total_history_size, dctx.of_table_ref(), nb_seq);
    let tables = SequenceTables {
        literal_length: dctx.ll_table_ref(),
        offset: dctx.of_table_ref(),
        match_length: dctx.ml_table_ref(),
        long_offsets: selection.long_offsets,
    };
    let state = init_sequence_state(
        seq_src,
        dctx.rep,
        tables.literal_length,
        tables.offset,
        tables.match_length,
    )?;

    let (end, rep) = if selection.prefetch {
        execute_sequences_ahead(&tables, state, dst, dst_pos, literals, nb_seq, dict)?
    } else {
        execute_sequences(&tables, state, dst, dst_pos, literals, nb_seq, dict)?
    };
    dctx.rep = rep;
    dctx.fse_entropy = true;
    Ok(end - dst_pos)
}

/// Executes each sequence after its decoding.
///
/// Returns the end of the output and the repeated offsets.
#[allow(clippy::too_many_arguments)]
fn execute_sequences(
    tables: &SequenceTables<'_>,
    mut state: SequenceState<'_>,
    dst: &mut [u8],
    mut op: usize,
    mut literals: LiteralSource<'_>,
    nb_seq: usize,
    dict: &[u8],
) -> Result<(usize, [usize; 3])> {
    for seq_nb in 0..nb_seq {
        let sequence = tables.decode(&mut state, seq_nb + 1 == nb_seq)?;
        op += execute_sequence(dst, op, sequence, &mut literals, dict)?;
    }
    if !state.bit_d.end_of_dstream() {
        return Err(ErrorCode::CorruptionDetected);
    }
    op += literals.copy_rest(dst, op)?;
    Ok((op, state.prev_offset))
}

/// Decodes the sequences ahead of their execution and prefetches their matches.
///
/// Returns the end of the output and the repeated offsets.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn execute_sequences_ahead(
    tables: &SequenceTables<'_>,
    mut state: SequenceState<'_>,
    dst: &mut [u8],
    mut op: usize,
    mut literals: LiteralSource<'_>,
    nb_seq: usize,
    dict: &[u8],
) -> Result<(usize, [usize; 3])> {
    let mut sequences = [Sequence {
        lit_length: 0,
        match_length: 0,
        offset: 0,
    }; SEQUENCES_AHEAD];
    let mut prefetch_pos = op;

    for seq_nb in 0..nb_seq {
        let sequence = tables.decode(&mut state, seq_nb + 1 == nb_seq)?;
        let slot = &mut sequences[seq_nb % SEQUENCES_AHEAD];
        let earlier = core::mem::replace(slot, sequence);
        if seq_nb >= SEQUENCES_AHEAD {
            op += execute_sequence(dst, op, earlier, &mut literals, dict)?;
        }
        prefetch_pos = prefetch_match(prefetch_pos, sequence, dst, dict);
    }
    if !state.bit_d.end_of_dstream() {
        return Err(ErrorCode::CorruptionDetected);
    }
    for seq_nb in nb_seq.saturating_sub(SEQUENCES_AHEAD)..nb_seq {
        let sequence = sequences[seq_nb % SEQUENCES_AHEAD];
        op += execute_sequence(dst, op, sequence, &mut literals, dict)?;
    }
    op += literals.copy_rest(dst, op)?;
    Ok((op, state.prev_offset))
}

/// Selects the loop for a block with `nb_seq` sequences.
fn select_sequence_decode_loop(
    total_history_size: usize,
    of_table: &seq::SeqTable,
    nb_seq: usize,
) -> SequenceDecodeSelection {
    let long_offsets = usize::BITS == 32 && total_history_size > zstd_max_short_offset();
    if !long_offsets && (total_history_size <= (1usize << 24) || nb_seq <= 8) {
        return SequenceDecodeSelection {
            prefetch: false,
            long_offsets,
        };
    }
    let info = offset_info(of_table, nb_seq);
    let min_share = if usize::BITS == 64 { 7 } else { 20 };
    SequenceDecodeSelection {
        prefetch: info.long_offset_share >= min_share,
        long_offsets: long_offsets && info.max_nb_additional_bits > stream_accumulator_min(),
    }
}

/// Returns the largest number of offset bits and the share of long offsets.
fn offset_info(of_table: &seq::SeqTable, nb_seq: usize) -> OffsetInfo {
    let mut info = OffsetInfo {
        long_offset_share: 0,
        max_nb_additional_bits: 0,
    };
    if nb_seq == 0 {
        return info;
    }
    let table_size = 1usize << of_table.table_log;
    for entry in of_table.entries[..table_size].iter() {
        let additional_bits = u32::from(entry.nb_additional_bits);
        info.max_nb_additional_bits = info.max_nb_additional_bits.max(additional_bits);
        if additional_bits > 22 {
            info.long_offset_share += 1;
        }
    }
    info.long_offset_share <<= seq::OFF_FSE_LOG - of_table.table_log;
    info
}

/// Returns the number of bits that the container always holds after a reload.
#[inline(always)]
fn stream_accumulator_min() -> u32 {
    if usize::BITS == 32 {
        STREAM_ACCUMULATOR_MIN_32
    } else {
        STREAM_ACCUMULATOR_MIN_64
    }
}

/// Returns the largest offset that needs no additional reload.
#[inline(always)]
fn zstd_max_short_offset() -> usize {
    if usize::BITS == 64 {
        usize::MAX
    } else {
        ((1usize << (STREAM_ACCUMULATOR_MIN_32 + 1)) - 1) - REP_START_VALUE.len()
    }
}

/// Prefetches the match of `sequence` and returns the output position behind it.
#[inline(always)]
fn prefetch_match(prefetch_pos: usize, sequence: Sequence, dst: &[u8], dict: &[u8]) -> usize {
    let match_start = prefetch_pos.wrapping_add(sequence.lit_length);
    let base = if sequence.offset > match_start {
        dict.as_ptr_range().end
    } else {
        dst.as_ptr()
    };
    let address = base.wrapping_add(match_start).wrapping_sub(sequence.offset);
    prefetch_l1(address);
    prefetch_l1(address.wrapping_add(CACHELINE_SIZE));
    match_start.wrapping_add(sequence.match_length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_history_with_long_offsets_selects_the_prefetching_loop() {
        let mut of_table = seq::SeqTable::new();
        of_table.table_log = seq::OFF_FSE_LOG;
        for entry in &mut of_table.entries[..32] {
            entry.nb_additional_bits = 24;
        }

        let small = select_sequence_decode_loop(1 << 24, &of_table, 100);
        let large = select_sequence_decode_loop((1 << 24) + 1, &of_table, 100);

        assert!(!small.prefetch);
        assert!(large.prefetch);
    }

    #[test]
    fn long_offsets_depend_on_the_register_size() {
        let mut of_table = seq::SeqTable::new();
        of_table.entries[0].nb_additional_bits = (STREAM_ACCUMULATOR_MIN_32 + 1) as u8;

        let selection = select_sequence_decode_loop(1 << 31, &of_table, 1);

        assert_eq!(selection.long_offsets, usize::BITS == 32);
    }
}
