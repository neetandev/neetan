use super::{ErrorCode, Result, bitstream, seq};
use crate::frame::ZSTD_WINDOWLOG_MAX_32;

/// Number of bits that a 64 bit container always holds after a reload.
pub(super) const STREAM_ACCUMULATOR_MIN_64: u32 = 57;
/// Number of bits that a 32 bit container always holds after a reload.
pub(super) const STREAM_ACCUMULATOR_MIN_32: u32 = 25;
/// Number of offset bits that a 32 bit container reads after an additional reload.
const LONG_OFFSETS_MAX_EXTRA_BITS_32: u32 = ZSTD_WINDOWLOG_MAX_32 - STREAM_ACCUMULATOR_MIN_32;

/// A number of literals and the match behind them.
#[derive(Clone, Copy, Debug)]
pub(super) struct Sequence {
    pub(super) lit_length: usize,
    pub(super) match_length: usize,
    pub(super) offset: usize,
}

/// State of the decoder of one sequence code.
#[derive(Clone, Copy, Debug)]
pub(super) struct SeqDState {
    pub(super) state: usize,
}

impl SeqDState {
    /// Reads the first state.
    #[inline(always)]
    fn init(bit_d: &mut bitstream::BitDStream<'_>, table: &seq::SeqTable) -> Result<Self> {
        let state = bit_d.read_bits(table.table_log);
        bit_d.reload();
        if state >= (1usize << table.table_log) {
            return Err(ErrorCode::CorruptionDetected);
        }
        Ok(Self { state })
    }

    /// Returns the table entry of the state.
    #[inline(always)]
    fn entry(self, table: &seq::SeqTable) -> Result<seq::SeqSymbol> {
        table
            .entries
            .get(self.state)
            .copied()
            .ok_or(ErrorCode::CorruptionDetected)
    }

    /// Reads the next state.
    #[inline(always)]
    fn update(&mut self, bit_d: &mut bitstream::BitDStream<'_>, next_state: u16, nb_bits: u8) {
        let low_bits = bit_d.read_bits_zero_ok(u32::from(nb_bits));
        self.state = usize::from(next_state) + low_bits;
    }
}

/// Bit stream, states and repeated offsets of a sequences section.
pub(super) struct SequenceState<'a> {
    pub(super) bit_d: bitstream::BitDStream<'a>,
    pub(super) state_ll: SeqDState,
    pub(super) state_of: SeqDState,
    pub(super) state_ml: SeqDState,
    pub(super) prev_offset: [usize; 3],
}

/// Starts the bit stream of a sequences section.
pub(super) fn init_sequence_state<'a>(
    seq_src: &'a [u8],
    rep: [usize; 3],
    ll_table: &seq::SeqTable,
    of_table: &seq::SeqTable,
    ml_table: &seq::SeqTable,
) -> Result<SequenceState<'a>> {
    let mut bit_d =
        bitstream::BitDStream::new(seq_src).map_err(|_| ErrorCode::CorruptionDetected)?;
    let state_ll = SeqDState::init(&mut bit_d, ll_table)?;
    let state_of = SeqDState::init(&mut bit_d, of_table)?;
    let state_ml = SeqDState::init(&mut bit_d, ml_table)?;
    Ok(SequenceState {
        bit_d,
        state_ll,
        state_of,
        state_ml,
        prev_offset: rep,
    })
}

/// Decodes the next sequence.
#[inline(always)]
pub(super) fn decode_sequence(
    seq_state: &mut SequenceState<'_>,
    ll_table: &seq::SeqTable,
    of_table: &seq::SeqTable,
    ml_table: &seq::SeqTable,
    long_offsets: bool,
    is_last_seq: bool,
) -> Result<Sequence> {
    let ll_info = seq_state.state_ll.entry(ll_table)?;
    let ml_info = seq_state.state_ml.entry(ml_table)?;
    let of_info = seq_state.state_of.entry(of_table)?;

    let mut lit_length = ll_info.base_value as usize;
    let mut match_length = ml_info.base_value as usize;
    let of_base = of_info.base_value as usize;
    let ll_bits = ll_info.nb_additional_bits;
    let ml_bits = ml_info.nb_additional_bits;
    let of_bits = of_info.nb_additional_bits;

    let offset = if of_bits > 1 {
        let offset =
            if usize::BITS == 32 && long_offsets && u32::from(of_bits) >= STREAM_ACCUMULATOR_MIN_32
            {
                let high_bits = u32::from(of_bits) - LONG_OFFSETS_MAX_EXTRA_BITS_32;
                let mut offset = of_base
                    + (seq_state.bit_d.read_bits_fast(high_bits) << LONG_OFFSETS_MAX_EXTRA_BITS_32);
                reload_sequence_bitstream_fast(&mut seq_state.bit_d);
                offset += seq_state
                    .bit_d
                    .read_bits_fast(LONG_OFFSETS_MAX_EXTRA_BITS_32);
                offset
            } else {
                let offset = of_base + seq_state.bit_d.read_bits_fast(u32::from(of_bits));
                if usize::BITS == 32 {
                    reload_sequence_bitstream_fast(&mut seq_state.bit_d);
                }
                offset
            };
        seq_state.prev_offset[2] = seq_state.prev_offset[1];
        seq_state.prev_offset[1] = seq_state.prev_offset[0];
        seq_state.prev_offset[0] = offset;
        offset
    } else {
        let ll0 = usize::from(ll_info.base_value == 0);
        if of_bits == 0 {
            let offset = seq_state.prev_offset[ll0];
            seq_state.prev_offset[1] = seq_state.prev_offset[1 - ll0];
            seq_state.prev_offset[0] = offset;
            offset
        } else {
            let offset_code = of_base + ll0 + seq_state.bit_d.read_bits_fast(1);
            let mut offset = if offset_code == 3 {
                seq_state.prev_offset[0].wrapping_sub(1)
            } else {
                seq_state.prev_offset[offset_code]
            };
            if offset == 0 {
                offset = usize::MAX;
            }
            if offset_code != 1 {
                seq_state.prev_offset[2] = seq_state.prev_offset[1];
            }
            seq_state.prev_offset[1] = seq_state.prev_offset[0];
            seq_state.prev_offset[0] = offset;
            offset
        }
    };

    if ml_bits > 0 {
        match_length += seq_state.bit_d.read_bits_fast(u32::from(ml_bits));
    }
    let total_bits = u32::from(ll_bits) + u32::from(ml_bits) + u32::from(of_bits);
    if usize::BITS == 32
        && u32::from(ml_bits) + u32::from(ll_bits)
            >= STREAM_ACCUMULATOR_MIN_32 - LONG_OFFSETS_MAX_EXTRA_BITS_32
    {
        reload_sequence_bitstream_fast(&mut seq_state.bit_d);
    }
    if usize::BITS == 64
        && total_bits
            >= STREAM_ACCUMULATOR_MIN_64 - (seq::LL_FSE_LOG + seq::ML_FSE_LOG + seq::OFF_FSE_LOG)
    {
        reload_sequence_bitstream_fast(&mut seq_state.bit_d);
    }
    if ll_bits > 0 {
        lit_length += seq_state.bit_d.read_bits_fast(u32::from(ll_bits));
    }
    if usize::BITS == 32 {
        reload_sequence_bitstream_fast(&mut seq_state.bit_d);
    }

    if !is_last_seq {
        seq_state
            .state_ll
            .update(&mut seq_state.bit_d, ll_info.next_state, ll_info.nb_bits);
        seq_state
            .state_ml
            .update(&mut seq_state.bit_d, ml_info.next_state, ml_info.nb_bits);
        if usize::BITS == 32 {
            reload_sequence_bitstream_fast(&mut seq_state.bit_d);
        }
        seq_state
            .state_of
            .update(&mut seq_state.bit_d, of_info.next_state, of_info.nb_bits);
        reload_sequence_bitstream_fast(&mut seq_state.bit_d);
    }

    Ok(Sequence {
        lit_length,
        match_length,
        offset,
    })
}

/// Refills the bit container.
#[inline(always)]
fn reload_sequence_bitstream_fast(bit_d: &mut bitstream::BitDStream<'_>) {
    let _ = bit_d.reload();
}
