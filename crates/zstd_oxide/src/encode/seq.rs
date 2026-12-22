use core::cmp::min;

use super::{
    bitstream::BitCStream,
    fse::{self, CState, CTable},
    hist,
};
use crate::{
    ErrorCode, Result, decode::fse as decode_fse, endian::load_le32, frame::ZSTD_BLOCKSIZE_MAX,
    hash::highbit32, sequence as seq_tables,
};

/// Smallest match length.
pub(super) const MINMATCH: u32 = 3;
/// Number of repeated offsets.
pub(super) const ZSTD_REP_NUM: usize = 3;
/// Repeated offsets at the start of a frame.
pub(super) const REP_START_VALUE: [u32; ZSTD_REP_NUM] = [1, 4, 8];
/// Largest literal length code.
pub(super) const MAX_LL: u8 = seq_tables::MAX_LL as u8;
/// Largest match length code.
pub(super) const MAX_ML: u8 = seq_tables::MAX_ML as u8;
/// Smallest number of sequences with a header of three bytes.
pub(super) const LONG_NB_SEQ: usize = 0x7F00;

/// Codes of the short literal lengths.
const LL_CODE: [u8; 64] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 16, 17, 17, 18, 18, 19, 19, 20, 20,
    20, 20, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22, 23, 23, 23, 23, 23, 23, 23, 23, 24, 24,
    24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24,
];
/// Codes of the short match lengths.
const ML_CODE: [u8; 128] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 32, 33, 33, 34, 34, 35, 35, 36, 36, 36, 36, 37, 37, 37, 37, 38, 38,
    38, 38, 38, 38, 38, 38, 39, 39, 39, 39, 39, 39, 39, 39, 40, 40, 40, 40, 40, 40, 40, 40, 40, 40,
    40, 40, 40, 40, 40, 40, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 42, 42,
    42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42, 42,
    42, 42, 42, 42, 42, 42,
];

/// The field of a sequence that exceeds 16 bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LongLengthType {
    None,
    LiteralLength,
    MatchLength,
}

/// A stored sequence. Its fields fill the 8 bytes without padding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub(super) struct SeqDef {
    pub(super) off_base: u32,
    pub(super) lit_length: u16,
    pub(super) ml_base: u16,
}

/// Literals and sequences of one block.
#[derive(Debug)]
pub(super) struct SeqStore<'a> {
    pub(super) sequences: &'a mut [SeqDef],
    pub(super) ll_code: &'a mut [u8],
    pub(super) ml_code: &'a mut [u8],
    pub(super) of_code: &'a mut [u8],
    literals: Option<&'a mut [u8]>,
    lit_size: usize,
    pub(super) nb_seq: usize,
    pub(super) long_length_type: LongLengthType,
    pub(super) long_length_pos: u32,
}

impl<'a> SeqStore<'a> {
    /// Borrows the buffers of an empty store.
    pub(super) fn new_with_literals(
        sequences: &'a mut [SeqDef],
        ll_code: &'a mut [u8],
        ml_code: &'a mut [u8],
        of_code: &'a mut [u8],
        literals: &'a mut [u8],
    ) -> Result<Self> {
        let capacity = sequences.len();
        if ll_code.len() < capacity || ml_code.len() < capacity || of_code.len() < capacity {
            return Err(ErrorCode::WorkSpaceTooSmall);
        }
        Ok(Self {
            sequences,
            ll_code,
            ml_code,
            of_code,
            literals: Some(literals),
            lit_size: 0,
            nb_seq: 0,
            long_length_type: LongLengthType::None,
            long_length_pos: 0,
        })
    }

    /// Adds literals and the match behind them.
    pub(super) fn store_seq(
        &mut self,
        literals: &[u8],
        off_base: u32,
        match_length: usize,
    ) -> Result<()> {
        let literal_buffer = self
            .literals
            .as_deref_mut()
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        let lit_end = self
            .lit_size
            .checked_add(literals.len())
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        if lit_end > literal_buffer.len() {
            return Err(ErrorCode::WorkSpaceTooSmall);
        }
        literal_buffer[self.lit_size..lit_end].copy_from_slice(literals);
        self.lit_size = lit_end;
        self.store_seq_only(literals.len(), off_base, match_length)
    }

    /// Returns the literals.
    pub(super) fn literals(&self) -> &[u8] {
        match &self.literals {
            Some(literals) => &literals[..self.lit_size],
            None => &[],
        }
    }

    /// Adds the literals behind the last match.
    pub(super) fn store_last_literals(&mut self, literals: &[u8]) -> Result<()> {
        let literal_buffer = self
            .literals
            .as_deref_mut()
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        let lit_end = self
            .lit_size
            .checked_add(literals.len())
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        if lit_end > literal_buffer.len() {
            return Err(ErrorCode::WorkSpaceTooSmall);
        }
        literal_buffer[self.lit_size..lit_end].copy_from_slice(literals);
        self.lit_size = lit_end;
        Ok(())
    }

    /// Adds a sequence without its literals.
    pub(super) fn store_seq_only(
        &mut self,
        lit_length: usize,
        off_base: u32,
        match_length: usize,
    ) -> Result<()> {
        if self.nb_seq >= self.sequences.len() {
            return Err(ErrorCode::WorkSpaceTooSmall);
        }
        if lit_length > ZSTD_BLOCKSIZE_MAX || match_length > ZSTD_BLOCKSIZE_MAX {
            return Err(ErrorCode::SrcSizeWrong);
        }
        if match_length < MINMATCH as usize {
            return Err(ErrorCode::SrcSizeWrong);
        }
        if lit_length > u16::MAX as usize {
            if self.long_length_type != LongLengthType::None {
                return Err(ErrorCode::ParameterCombinationUnsupported);
            }
            self.long_length_type = LongLengthType::LiteralLength;
            self.long_length_pos = self.nb_seq as u32;
        }

        let ml_base = match_length - MINMATCH as usize;
        if ml_base > u16::MAX as usize {
            if self.long_length_type != LongLengthType::None {
                return Err(ErrorCode::ParameterCombinationUnsupported);
            }
            self.long_length_type = LongLengthType::MatchLength;
            self.long_length_pos = self.nb_seq as u32;
        }

        self.sequences[self.nb_seq] = SeqDef {
            off_base,
            lit_length: lit_length as u16,
            ml_base: ml_base as u16,
        };
        self.nb_seq += 1;
        Ok(())
    }

    /// Calculates the codes and returns whether an offset needs an additional flush.
    pub(super) fn seq_to_codes(&mut self) -> bool {
        let mut long_offsets = false;
        for index in 0..self.nb_seq {
            let sequence = self.sequences[index];
            let of_code = highbit32(sequence.off_base);
            self.ll_code[index] = ll_code(u32::from(sequence.lit_length));
            self.of_code[index] = of_code as u8;
            self.ml_code[index] = ml_code(u32::from(sequence.ml_base));
            if usize::BITS == 32 && of_code >= 25 {
                long_offsets = true;
            }
        }
        if self.long_length_type == LongLengthType::LiteralLength {
            self.ll_code[self.long_length_pos as usize] = MAX_LL;
        }
        if self.long_length_type == LongLengthType::MatchLength {
            self.ml_code[self.long_length_pos as usize] = MAX_ML;
        }
        long_offsets
    }
}

/// Returns the offset value of a repeated offset.
pub(super) const fn repcode_to_offbase(repcode: u32) -> u32 {
    repcode
}

/// Returns the offset value of an offset.
pub(super) const fn offset_to_offbase(offset: u32) -> u32 {
    offset + ZSTD_REP_NUM as u32
}

/// Returns whether an offset value holds an offset.
pub(super) const fn offbase_is_offset(off_base: u32) -> bool {
    off_base > ZSTD_REP_NUM as u32
}

/// Returns the offset of an offset value.
pub(super) const fn offbase_to_offset(off_base: u32) -> u32 {
    off_base - ZSTD_REP_NUM as u32
}

/// Updates the repeated offsets after a sequence.
#[cfg(test)]
fn update_rep(rep: &mut [u32; ZSTD_REP_NUM], off_base: u32, ll0: u32) {
    if offbase_is_offset(off_base) {
        rep[2] = rep[1];
        rep[1] = rep[0];
        rep[0] = offbase_to_offset(off_base);
    } else {
        let rep_code = off_base - 1 + ll0;
        if rep_code > 0 {
            let current_offset = if rep_code == ZSTD_REP_NUM as u32 {
                rep[0] - 1
            } else {
                rep[rep_code as usize]
            };
            if rep_code >= 2 {
                rep[2] = rep[1];
            }
            rep[1] = rep[0];
            rep[0] = current_offset;
        }
    }
}

/// Returns the code of a literal length.
pub(super) fn ll_code(lit_length: u32) -> u8 {
    if lit_length > 63 {
        (highbit32(lit_length) + 19) as u8
    } else {
        LL_CODE[lit_length as usize]
    }
}

/// Returns the code of a match length, reduced by the smallest match length.
pub(super) fn ml_code(ml_base: u32) -> u8 {
    if ml_base > 127 {
        (highbit32(ml_base) + 36) as u8
    } else {
        ML_CODE[ml_base as usize]
    }
}

/// Encoding of a sequence code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SymbolEncodingType {
    Basic,
    Rle,
    Compressed,
    Repeat,
}

/// Whether a later block can reuse a table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FseRepeat {
    None,
    Check,
    Valid,
}

/// Whether the predefined table supports all codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DefaultPolicy {
    Disallowed,
    Allowed,
}

/// Cost of a probability in 1/256 steps, scaled by 256.
const INVERSE_PROBABILITY_LOG256: [u32; 256] = [
    0, 2048, 1792, 1642, 1536, 1453, 1386, 1329, 1280, 1236, 1197, 1162, 1130, 1100, 1073, 1047,
    1024, 1001, 980, 960, 941, 923, 906, 889, 874, 859, 844, 830, 817, 804, 791, 779, 768, 756,
    745, 734, 724, 714, 704, 694, 685, 676, 667, 658, 650, 642, 633, 626, 618, 610, 603, 595, 588,
    581, 574, 567, 561, 554, 548, 542, 535, 529, 523, 517, 512, 506, 500, 495, 489, 484, 478, 473,
    468, 463, 458, 453, 448, 443, 438, 434, 429, 424, 420, 415, 411, 407, 402, 398, 394, 390, 386,
    382, 377, 373, 370, 366, 362, 358, 354, 350, 347, 343, 339, 336, 332, 329, 325, 322, 318, 315,
    311, 308, 305, 302, 298, 295, 292, 289, 286, 282, 279, 276, 273, 270, 267, 264, 261, 258, 256,
    253, 250, 247, 244, 241, 239, 236, 233, 230, 228, 225, 222, 220, 217, 215, 212, 209, 207, 204,
    202, 199, 197, 194, 192, 190, 187, 185, 182, 180, 178, 175, 173, 171, 168, 166, 164, 162, 159,
    157, 155, 153, 151, 149, 146, 144, 142, 140, 138, 136, 134, 132, 130, 128, 126, 123, 121, 119,
    117, 115, 114, 112, 110, 108, 106, 104, 102, 100, 98, 96, 94, 93, 91, 89, 87, 85, 83, 82, 80,
    78, 76, 74, 73, 71, 69, 67, 66, 64, 62, 61, 59, 57, 55, 54, 52, 50, 49, 47, 46, 44, 42, 41, 39,
    37, 36, 34, 33, 31, 30, 28, 26, 25, 23, 22, 20, 19, 17, 16, 14, 13, 11, 10, 8, 7, 5, 4, 2, 1,
];

/// Selects the encoding with the lowest cost.
#[allow(clippy::too_many_arguments)]
pub(super) fn select_encoding_type(
    repeat_mode: &mut FseRepeat,
    count: &[u32],
    max: u32,
    most_frequent: usize,
    nb_seq: usize,
    fse_log: u32,
    prev_ctable: &CTable,
    default_norm: &[i16],
    default_norm_log: u32,
    is_default_allowed: DefaultPolicy,
) -> Result<SymbolEncodingType> {
    if most_frequent == nb_seq {
        *repeat_mode = FseRepeat::None;
        if is_default_allowed == DefaultPolicy::Allowed && nb_seq <= 2 {
            return Ok(SymbolEncodingType::Basic);
        }
        return Ok(SymbolEncodingType::Rle);
    }

    let basic_cost = if is_default_allowed == DefaultPolicy::Allowed {
        Some(cross_entropy_cost(
            default_norm,
            default_norm_log,
            count,
            max,
        )?)
    } else {
        None
    };
    let repeat_cost = if *repeat_mode != FseRepeat::None {
        fse_bit_cost(prev_ctable, count, max).ok()
    } else {
        None
    };
    let ncount_cost = ncount_cost(count, max, nb_seq, fse_log)?;
    let compressed_cost = (ncount_cost << 3) + entropy_cost(count, max, nb_seq)?;

    if let Some(basic_cost) = basic_cost
        && basic_cost <= repeat_cost.unwrap_or(usize::MAX)
        && basic_cost <= compressed_cost
    {
        *repeat_mode = FseRepeat::None;
        return Ok(SymbolEncodingType::Basic);
    }
    if let Some(repeat_cost) = repeat_cost
        && repeat_cost <= compressed_cost
    {
        return Ok(SymbolEncodingType::Repeat);
    }

    *repeat_mode = FseRepeat::Check;
    Ok(SymbolEncodingType::Compressed)
}

/// Selected encodings and the size of the table headers.
#[derive(Clone, Copy, Debug)]
pub(super) struct SequenceEncodingStats {
    pub(super) ll_type: SymbolEncodingType,
    pub(super) of_type: SymbolEncodingType,
    pub(super) ml_type: SymbolEncodingType,
    pub(super) last_count_size: usize,
    pub(super) long_offsets: bool,
    pub(super) size: usize,
}

/// Encoding tables of the sequence codes and their reuse modes.
#[derive(Clone, Debug)]
pub(super) struct FseCTables {
    pub(super) lit_length: CTable,
    pub(super) offset_bits: CTable,
    pub(super) match_length: CTable,
    pub(super) lit_length_repeat_mode: FseRepeat,
    pub(super) offset_bits_repeat_mode: FseRepeat,
    pub(super) match_length_repeat_mode: FseRepeat,
}

impl FseCTables {
    /// Returns the predefined tables without reuse.
    pub(super) fn new_default() -> Result<Self> {
        let mut lit_length = CTable::new();
        lit_length.build_from_norm(
            &seq_tables::LL_DEFAULT_NORM,
            seq_tables::MAX_LL as u32,
            seq_tables::LL_DEFAULT_NORM_LOG,
        )?;
        let mut offset_bits = CTable::new();
        offset_bits.build_from_norm(
            &seq_tables::OF_DEFAULT_NORM,
            seq_tables::DEFAULT_MAX_OFF as u32,
            seq_tables::OF_DEFAULT_NORM_LOG,
        )?;
        let mut match_length = CTable::new();
        match_length.build_from_norm(
            &seq_tables::ML_DEFAULT_NORM,
            seq_tables::MAX_ML as u32,
            seq_tables::ML_DEFAULT_NORM_LOG,
        )?;
        Ok(Self {
            lit_length,
            offset_bits,
            match_length,
            lit_length_repeat_mode: FseRepeat::None,
            offset_bits_repeat_mode: FseRepeat::None,
            match_length_repeat_mode: FseRepeat::None,
        })
    }

    /// Reads the tables and offsets of a dictionary and returns their size.
    pub(super) fn from_dictionary(src: &[u8]) -> Result<(Self, [u32; ZSTD_REP_NUM], usize)> {
        let mut ip = 0usize;

        let offcode_ncount = read_dictionary_ncount(
            &src[ip..],
            seq_tables::MAX_OFF as u32,
            seq_tables::OFF_FSE_LOG,
        )?;
        ip = ip
            .checked_add(offcode_ncount.bytes_read)
            .ok_or(ErrorCode::DictionaryCorrupted)?;
        let mut offset_bits = CTable::new();
        offset_bits
            .build_from_norm(
                &offcode_ncount.normalized_counter,
                seq_tables::MAX_OFF as u32,
                offcode_ncount.table_log,
            )
            .map_err(|_| ErrorCode::DictionaryCorrupted)?;

        let match_length_ncount = read_dictionary_ncount(
            &src[ip..],
            seq_tables::MAX_ML as u32,
            seq_tables::ML_FSE_LOG,
        )?;
        ip = ip
            .checked_add(match_length_ncount.bytes_read)
            .ok_or(ErrorCode::DictionaryCorrupted)?;
        let mut match_length = CTable::new();
        match_length
            .build_from_norm(
                &match_length_ncount.normalized_counter,
                match_length_ncount.max_symbol_value,
                match_length_ncount.table_log,
            )
            .map_err(|_| ErrorCode::DictionaryCorrupted)?;
        let match_length_repeat_mode = dict_ncount_repeat(
            &match_length_ncount.normalized_counter,
            match_length_ncount.max_symbol_value,
            seq_tables::MAX_ML as u32,
        );

        let lit_length_ncount = read_dictionary_ncount(
            &src[ip..],
            seq_tables::MAX_LL as u32,
            seq_tables::LL_FSE_LOG,
        )?;
        ip = ip
            .checked_add(lit_length_ncount.bytes_read)
            .ok_or(ErrorCode::DictionaryCorrupted)?;
        let mut lit_length = CTable::new();
        lit_length
            .build_from_norm(
                &lit_length_ncount.normalized_counter,
                lit_length_ncount.max_symbol_value,
                lit_length_ncount.table_log,
            )
            .map_err(|_| ErrorCode::DictionaryCorrupted)?;
        let lit_length_repeat_mode = dict_ncount_repeat(
            &lit_length_ncount.normalized_counter,
            lit_length_ncount.max_symbol_value,
            seq_tables::MAX_LL as u32,
        );

        let rep_end = ip.checked_add(12).ok_or(ErrorCode::DictionaryCorrupted)?;
        if rep_end > src.len() {
            return Err(ErrorCode::DictionaryCorrupted);
        }

        let dict_content_size = src.len() - rep_end;
        let mut rep = [0u32; ZSTD_REP_NUM];
        for value in &mut rep {
            *value = load_le32(src, ip);
            if *value == 0 || *value as usize > dict_content_size {
                return Err(ErrorCode::DictionaryCorrupted);
            }
            ip += 4;
        }

        let offcode_max = if dict_content_size <= u32::MAX as usize - ZSTD_BLOCKSIZE_MAX {
            highbit32((dict_content_size + ZSTD_BLOCKSIZE_MAX) as u32)
        } else {
            seq_tables::MAX_OFF as u32
        };
        let offset_bits_repeat_mode = dict_ncount_repeat(
            &offcode_ncount.normalized_counter,
            offcode_ncount.max_symbol_value,
            min(offcode_max, seq_tables::MAX_OFF as u32),
        );

        Ok((
            Self {
                lit_length,
                offset_bits,
                match_length,
                lit_length_repeat_mode,
                offset_bits_repeat_mode,
                match_length_repeat_mode,
            },
            rep,
            rep_end,
        ))
    }

    /// Requires a check before the offset table is reused.
    pub(super) fn invalidate_offset_repeat_if_valid(&mut self) {
        if self.offset_bits_repeat_mode == FseRepeat::Valid {
            self.offset_bits_repeat_mode = FseRepeat::Check;
        }
    }
}

/// Reads a table header of a dictionary.
fn read_dictionary_ncount(
    src: &[u8],
    max_symbol_value: u32,
    max_table_log: u32,
) -> Result<decode_fse::NCount> {
    let ncount = decode_fse::read_ncount(src, max_symbol_value)
        .map_err(|_| ErrorCode::DictionaryCorrupted)?;
    if ncount.max_symbol_value > max_symbol_value || ncount.table_log > max_table_log {
        return Err(ErrorCode::DictionaryCorrupted);
    }
    Ok(ncount)
}

/// Returns the reuse mode of a dictionary table.
fn dict_ncount_repeat(
    normalized_counter: &[i16],
    dict_max_symbol: u32,
    max_symbol: u32,
) -> FseRepeat {
    if dict_max_symbol < max_symbol {
        return FseRepeat::Check;
    }
    for &normalized in normalized_counter.iter().take(max_symbol as usize + 1) {
        if normalized == 0 {
            return FseRepeat::Check;
        }
    }
    FseRepeat::Valid
}

/// Selects the encodings, builds the tables and writes their headers.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_sequences_statistics(
    seq_store: &mut SeqStore<'_>,
    prev_entropy: &FseCTables,
    next_entropy: &mut FseCTables,
    dst: &mut [u8],
    count_workspace: &mut [u32],
    hist_workspace: &mut [u32],
) -> Result<SequenceEncodingStats> {
    let nb_seq = seq_store.nb_seq;
    if nb_seq == 0 {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let long_offsets = seq_store.seq_to_codes();
    let mut op = 0usize;
    let mut last_count_size = 0usize;

    let mut max = seq_tables::MAX_LL as u32;
    let most_frequent = hist::count_fast_wksp(
        count_workspace,
        &mut max,
        &seq_store.ll_code[..nb_seq],
        hist_workspace,
    )?;
    next_entropy.lit_length_repeat_mode = prev_entropy.lit_length_repeat_mode;
    let ll_type = select_encoding_type(
        &mut next_entropy.lit_length_repeat_mode,
        count_workspace,
        max,
        most_frequent,
        nb_seq,
        seq_tables::LL_FSE_LOG,
        &prev_entropy.lit_length,
        &seq_tables::LL_DEFAULT_NORM,
        seq_tables::LL_DEFAULT_NORM_LOG,
        DefaultPolicy::Allowed,
    )?;
    let count_size = build_ctable(
        &mut dst[op..],
        &mut next_entropy.lit_length,
        seq_tables::LL_FSE_LOG,
        ll_type,
        count_workspace,
        max,
        &seq_store.ll_code[..nb_seq],
        nb_seq,
        &seq_tables::LL_DEFAULT_NORM,
        seq_tables::LL_DEFAULT_NORM_LOG,
        seq_tables::MAX_LL as u32,
        Some(&prev_entropy.lit_length),
    )?;
    if ll_type == SymbolEncodingType::Compressed {
        last_count_size = count_size;
    }
    op += count_size;

    max = seq_tables::MAX_OFF as u32;
    let most_frequent = hist::count_fast_wksp(
        count_workspace,
        &mut max,
        &seq_store.of_code[..nb_seq],
        hist_workspace,
    )?;
    let default_policy = if max <= seq_tables::DEFAULT_MAX_OFF as u32 {
        DefaultPolicy::Allowed
    } else {
        DefaultPolicy::Disallowed
    };
    next_entropy.offset_bits_repeat_mode = prev_entropy.offset_bits_repeat_mode;
    let of_type = select_encoding_type(
        &mut next_entropy.offset_bits_repeat_mode,
        count_workspace,
        max,
        most_frequent,
        nb_seq,
        seq_tables::OFF_FSE_LOG,
        &prev_entropy.offset_bits,
        &seq_tables::OF_DEFAULT_NORM,
        seq_tables::OF_DEFAULT_NORM_LOG,
        default_policy,
    )?;
    let count_size = build_ctable(
        &mut dst[op..],
        &mut next_entropy.offset_bits,
        seq_tables::OFF_FSE_LOG,
        of_type,
        count_workspace,
        max,
        &seq_store.of_code[..nb_seq],
        nb_seq,
        &seq_tables::OF_DEFAULT_NORM,
        seq_tables::OF_DEFAULT_NORM_LOG,
        seq_tables::DEFAULT_MAX_OFF as u32,
        Some(&prev_entropy.offset_bits),
    )?;
    if of_type == SymbolEncodingType::Compressed {
        last_count_size = count_size;
    }
    op += count_size;

    max = seq_tables::MAX_ML as u32;
    let most_frequent = hist::count_fast_wksp(
        count_workspace,
        &mut max,
        &seq_store.ml_code[..nb_seq],
        hist_workspace,
    )?;
    next_entropy.match_length_repeat_mode = prev_entropy.match_length_repeat_mode;
    let ml_type = select_encoding_type(
        &mut next_entropy.match_length_repeat_mode,
        count_workspace,
        max,
        most_frequent,
        nb_seq,
        seq_tables::ML_FSE_LOG,
        &prev_entropy.match_length,
        &seq_tables::ML_DEFAULT_NORM,
        seq_tables::ML_DEFAULT_NORM_LOG,
        DefaultPolicy::Allowed,
    )?;
    let count_size = build_ctable(
        &mut dst[op..],
        &mut next_entropy.match_length,
        seq_tables::ML_FSE_LOG,
        ml_type,
        count_workspace,
        max,
        &seq_store.ml_code[..nb_seq],
        nb_seq,
        &seq_tables::ML_DEFAULT_NORM,
        seq_tables::ML_DEFAULT_NORM_LOG,
        seq_tables::MAX_ML as u32,
        Some(&prev_entropy.match_length),
    )?;
    if ml_type == SymbolEncodingType::Compressed {
        last_count_size = count_size;
    }
    op += count_size;

    Ok(SequenceEncodingStats {
        ll_type,
        of_type,
        ml_type,
        last_count_size,
        long_offsets,
        size: op,
    })
}

/// Writes the sequences section, or returns 0 for a raw block.
pub(super) fn encode_sequence_section(
    dst: &mut [u8],
    seq_store: &mut SeqStore<'_>,
    prev_entropy: &FseCTables,
    next_entropy: &mut FseCTables,
    count_workspace: &mut [u32],
    hist_workspace: &mut [u32],
) -> Result<usize> {
    if dst.len() < 4 {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    let nb_seq = seq_store.nb_seq;
    let mut op = write_sequence_count(dst, nb_seq)?;
    if nb_seq == 0 {
        *next_entropy = prev_entropy.clone();
        return Ok(op);
    }

    let seq_head_pos = op;
    op += 1;
    let stats = build_sequences_statistics(
        seq_store,
        prev_entropy,
        next_entropy,
        &mut dst[op..],
        count_workspace,
        hist_workspace,
    )?;
    dst[seq_head_pos] = (symbol_encoding_code(stats.ll_type) << 6)
        | (symbol_encoding_code(stats.of_type) << 4)
        | (symbol_encoding_code(stats.ml_type) << 2);
    op += stats.size;

    let bitstream_size = encode_sequences(
        &mut dst[op..],
        &next_entropy.match_length,
        &seq_store.ml_code[..nb_seq],
        &next_entropy.offset_bits,
        &seq_store.of_code[..nb_seq],
        &next_entropy.lit_length,
        &seq_store.ll_code[..nb_seq],
        &seq_store.sequences[..],
        nb_seq,
        stats.long_offsets,
    )?;
    op += bitstream_size;

    if stats.last_count_size != 0 && stats.last_count_size + bitstream_size < 4 {
        return Ok(0);
    }

    Ok(op)
}

/// Writes the number of sequences and returns the size of the field.
pub(super) fn write_sequence_count(dst: &mut [u8], nb_seq: usize) -> Result<usize> {
    if nb_seq < 128 {
        if dst.is_empty() {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        dst[0] = nb_seq as u8;
        Ok(1)
    } else if nb_seq < LONG_NB_SEQ {
        if dst.len() < 2 {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        dst[0] = ((nb_seq >> 8) + 0x80) as u8;
        dst[1] = nb_seq as u8;
        Ok(2)
    } else {
        if dst.len() < 3 {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        dst[0] = 0xFF;
        let value = (nb_seq - LONG_NB_SEQ) as u16;
        dst[1..3].copy_from_slice(&value.to_le_bytes());
        Ok(3)
    }
}

/// Returns the header code of an encoding.
pub(super) const fn symbol_encoding_code(encoding_type: SymbolEncodingType) -> u8 {
    match encoding_type {
        SymbolEncodingType::Basic => 0,
        SymbolEncodingType::Rle => 1,
        SymbolEncodingType::Compressed => 2,
        SymbolEncodingType::Repeat => 3,
    }
}

/// Builds the table of an encoding, writes its header and returns the header size.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_ctable(
    dst: &mut [u8],
    next_ctable: &mut CTable,
    fse_log: u32,
    encoding_type: SymbolEncodingType,
    count: &mut [u32],
    max: u32,
    code_table: &[u8],
    nb_seq: usize,
    default_norm: &[i16],
    default_norm_log: u32,
    default_max: u32,
    prev_ctable: Option<&CTable>,
) -> Result<usize> {
    match encoding_type {
        SymbolEncodingType::Rle => {
            if dst.is_empty() {
                return Err(ErrorCode::DstSizeTooSmall);
            }
            if code_table.is_empty() {
                return Err(ErrorCode::SrcSizeWrong);
            }
            next_ctable.build_rle(max as u8);
            dst[0] = code_table[0];
            Ok(1)
        }
        SymbolEncodingType::Repeat => {
            let prev = prev_ctable.ok_or(ErrorCode::Generic)?;
            *next_ctable = prev.clone();
            Ok(0)
        }
        SymbolEncodingType::Basic => {
            next_ctable.build_from_norm(default_norm, default_max, default_norm_log)?;
            Ok(0)
        }
        SymbolEncodingType::Compressed => {
            if nb_seq == 0 || code_table.len() < nb_seq || count.len() <= max as usize {
                return Err(ErrorCode::SrcSizeWrong);
            }
            let mut norm = [0i16; fse::FSE_MAX_SYMBOL_VALUE + 1];
            let mut nb_seq_1 = nb_seq;
            let table_log = fse::optimal_table_log(fse_log, nb_seq, max);
            let last_symbol = usize::from(code_table[nb_seq - 1]);
            if count[last_symbol] > 1 {
                count[last_symbol] -= 1;
                nb_seq_1 -= 1;
            }
            if nb_seq_1 <= 1 {
                return Err(ErrorCode::Generic);
            }
            fse::normalize_count(
                &mut norm,
                table_log,
                count,
                nb_seq_1,
                max,
                use_low_prob_count(nb_seq_1),
            )?;
            let ncount_size = fse::write_ncount(dst, &norm, max, table_log)?;
            next_ctable.build_from_norm(&norm, max, table_log)?;
            Ok(ncount_size)
        }
    }
}

/// Writes the bit stream of the sequences and returns its size.
#[allow(clippy::too_many_arguments)]
pub(super) fn encode_sequences(
    dst: &mut [u8],
    ctable_match_length: &CTable,
    ml_code_table: &[u8],
    ctable_offset_bits: &CTable,
    of_code_table: &[u8],
    ctable_lit_length: &CTable,
    ll_code_table: &[u8],
    sequences: &[SeqDef],
    nb_seq: usize,
    long_offsets: bool,
) -> Result<usize> {
    if nb_seq == 0
        || sequences.len() < nb_seq
        || ml_code_table.len() < nb_seq
        || of_code_table.len() < nb_seq
        || ll_code_table.len() < nb_seq
    {
        return Err(ErrorCode::SrcSizeWrong);
    }

    let mut block_stream = BitCStream::new(dst)?;
    let last = nb_seq - 1;
    let mut state_match_length = CState::init2(ctable_match_length, ml_code_table[last])?;
    let mut state_offset_bits = CState::init2(ctable_offset_bits, of_code_table[last])?;
    let mut state_lit_length = CState::init2(ctable_lit_length, ll_code_table[last])?;

    let ll_bits = u32::from(seq_tables::LL_BITS[usize::from(ll_code_table[last])]);
    let ml_bits = u32::from(seq_tables::ML_BITS[usize::from(ml_code_table[last])]);
    let of_bits = u32::from(of_code_table[last]);
    block_stream.add_bits(usize::from(sequences[last].lit_length), ll_bits);
    if usize::BITS == 32 {
        block_stream.flush_bits();
    }
    block_stream.add_bits(usize::from(sequences[last].ml_base), ml_bits);
    if usize::BITS == 32 {
        block_stream.flush_bits();
    }
    add_offset_bits(
        &mut block_stream,
        sequences[last].off_base,
        of_bits,
        long_offsets,
    );
    block_stream.flush_bits();

    for n in (0..last).rev() {
        let ll_code = ll_code_table[n];
        let of_code = of_code_table[n];
        let ml_code = ml_code_table[n];
        let ll_bits = u32::from(seq_tables::LL_BITS[usize::from(ll_code)]);
        let of_bits = u32::from(of_code);
        let ml_bits = u32::from(seq_tables::ML_BITS[usize::from(ml_code)]);

        state_offset_bits.encode_symbol(&mut block_stream, ctable_offset_bits, of_code)?;
        state_match_length.encode_symbol(&mut block_stream, ctable_match_length, ml_code)?;
        if usize::BITS == 32 {
            block_stream.flush_bits();
        }
        state_lit_length.encode_symbol(&mut block_stream, ctable_lit_length, ll_code)?;
        if usize::BITS == 32
            || of_bits + ml_bits + ll_bits
                >= 64
                    - 7
                    - (seq_tables::LL_FSE_LOG + seq_tables::ML_FSE_LOG + seq_tables::OFF_FSE_LOG)
        {
            block_stream.flush_bits();
        }

        block_stream.add_bits(usize::from(sequences[n].lit_length), ll_bits);
        if usize::BITS == 32 && ll_bits + ml_bits > 24 {
            block_stream.flush_bits();
        }
        block_stream.add_bits(usize::from(sequences[n].ml_base), ml_bits);
        if usize::BITS == 32 || of_bits + ml_bits + ll_bits > 56 {
            block_stream.flush_bits();
        }
        add_offset_bits(
            &mut block_stream,
            sequences[n].off_base,
            of_bits,
            long_offsets,
        );
        block_stream.flush_bits();
    }

    state_match_length.flush(&mut block_stream);
    state_offset_bits.flush(&mut block_stream);
    state_lit_length.flush(&mut block_stream);
    block_stream.close()
}

/// Adds the additional bits of an offset.
fn add_offset_bits(
    block_stream: &mut BitCStream<'_>,
    off_base: u32,
    of_bits: u32,
    long_offsets: bool,
) {
    if long_offsets {
        let extra_bits = of_bits - min(of_bits, stream_accumulator_min() - 1);
        if extra_bits != 0 {
            block_stream.add_bits(off_base as usize, extra_bits);
            block_stream.flush_bits();
        }
        block_stream.add_bits((off_base >> extra_bits) as usize, of_bits - extra_bits);
    } else {
        block_stream.add_bits(off_base as usize, of_bits);
    }
}

/// Returns whether rare codes get a probability below one.
fn use_low_prob_count(nb_seq: usize) -> bool {
    nb_seq >= 2048
}

/// Returns the size of a table header.
fn ncount_cost(count: &[u32], max: u32, nb_seq: usize, fse_log: u32) -> Result<usize> {
    let mut header = [0u8; fse::FSE_NCOUNTBOUND];
    let mut norm = [0i16; fse::FSE_MAX_SYMBOL_VALUE + 1];
    let table_log = fse::optimal_table_log(fse_log, nb_seq, max);
    fse::normalize_count(
        &mut norm,
        table_log,
        count,
        nb_seq,
        max,
        use_low_prob_count(nb_seq),
    )?;
    fse::write_ncount(&mut header, &norm, max, table_log)
}

/// Returns the number of bits for a histogram with an ideal table.
fn entropy_cost(count: &[u32], max: u32, total: usize) -> Result<usize> {
    if count.len() <= max as usize || total == 0 {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let mut cost = 0usize;
    for &symbol_count in count.iter().take(max as usize + 1) {
        let mut norm = (256 * symbol_count as usize) / total;
        if symbol_count != 0 && norm == 0 {
            norm = 1;
        }
        cost += symbol_count as usize * INVERSE_PROBABILITY_LOG256[norm] as usize;
    }
    Ok(cost >> 8)
}

/// Returns the number of bits for a histogram with an existing table.
fn fse_bit_cost(ctable: &CTable, count: &[u32], max: u32) -> Result<usize> {
    /// Number of fraction bits in a cost.
    const ACCURACY_LOG: u32 = 8;
    if ctable.max_symbol_value() < max {
        return Err(ErrorCode::Generic);
    }
    let mut cost = 0usize;
    for (symbol, &symbol_count) in count.iter().enumerate().take(max as usize + 1) {
        if symbol_count == 0 {
            continue;
        }
        let bad_cost = (ctable.table_log() + 1) << ACCURACY_LOG;
        let bit_cost = ctable.bit_cost(symbol as u32, ACCURACY_LOG)?;
        if bit_cost >= bad_cost {
            return Err(ErrorCode::Generic);
        }
        cost += symbol_count as usize * bit_cost as usize;
    }
    Ok(cost >> ACCURACY_LOG)
}

/// Returns the number of bits for a histogram with normalized counts.
fn cross_entropy_cost(norm: &[i16], accuracy_log: u32, count: &[u32], max: u32) -> Result<usize> {
    if norm.len() <= max as usize || count.len() <= max as usize || accuracy_log > 8 {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let shift = 8 - accuracy_log;
    let mut cost = 0usize;
    for symbol in 0..=max as usize {
        let norm_acc = if norm[symbol] != -1 {
            norm[symbol] as u32
        } else {
            1
        };
        let norm256 = norm_acc << shift;
        cost += count[symbol] as usize * INVERSE_PROBABILITY_LOG256[norm256 as usize] as usize;
    }
    Ok(cost >> 8)
}

/// Returns the number of bits that the container always has free after a flush.
const fn stream_accumulator_min() -> u32 {
    if usize::BITS == 32 { 25 } else { 57 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_length_codes_match_reference_boundaries() {
        assert_eq!(ll_code(0), 0);
        assert_eq!(ll_code(15), 15);
        assert_eq!(ll_code(16), 16);
        assert_eq!(ll_code(63), 24);
        assert_eq!(ll_code(64), 25);
    }

    #[test]
    fn match_length_codes_match_reference_boundaries() {
        assert_eq!(ml_code(0), 0);
        assert_eq!(ml_code(31), 31);
        assert_eq!(ml_code(32), 32);
        assert_eq!(ml_code(127), 42);
        assert_eq!(ml_code(128), 43);
    }

    #[test]
    fn seq_to_codes_marks_long_lengths() {
        let mut sequences = [SeqDef::default(); 1];
        let mut ll = [0u8; 1];
        let mut ml = [0u8; 1];
        let mut of = [0u8; 1];
        let mut literals = [0u8; 0];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();
        store
            .store_seq_only(70_000, offset_to_offbase(4), 3)
            .unwrap();
        store.seq_to_codes();
        assert_eq!(store.ll_code[0], MAX_LL);
        assert_eq!(store.of_code[0], 2);
    }

    #[test]
    fn store_seq_copies_literals_and_sequence() {
        let mut sequences = [SeqDef::default(); 1];
        let mut ll = [0u8; 1];
        let mut ml = [0u8; 1];
        let mut of = [0u8; 1];
        let mut literals = [0u8; 8];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();

        store
            .store_seq(b"abc", offset_to_offbase(4), MINMATCH as usize + 2)
            .unwrap();

        assert_eq!(store.literals(), b"abc");
        assert_eq!(store.nb_seq, 1);
        assert_eq!(
            store.sequences[0],
            SeqDef {
                off_base: offset_to_offbase(4),
                lit_length: 3,
                ml_base: 2,
            }
        );
    }

    #[test]
    fn store_seq_rejects_tiny_literal_buffer() {
        let mut sequences = [SeqDef::default(); 1];
        let mut ll = [0u8; 1];
        let mut ml = [0u8; 1];
        let mut of = [0u8; 1];
        let mut literals = [0u8; 2];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();

        let err = store
            .store_seq(b"abc", offset_to_offbase(4), MINMATCH as usize)
            .unwrap_err();

        assert_eq!(err, ErrorCode::WorkSpaceTooSmall);
    }

    #[test]
    fn store_last_literals_appends_without_sequence() {
        let mut sequences = [SeqDef::default(); 1];
        let mut ll = [0u8; 1];
        let mut ml = [0u8; 1];
        let mut of = [0u8; 1];
        let mut literals = [0u8; 8];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();

        store.store_last_literals(b"tail").unwrap();

        assert_eq!(store.literals(), b"tail");
        assert_eq!(store.nb_seq, 0);
    }

    #[test]
    fn repcodes_update_like_reference() {
        let mut rep = REP_START_VALUE;
        update_rep(&mut rep, offset_to_offbase(12), 0);
        assert_eq!(rep, [12, 1, 4]);
        update_rep(&mut rep, repcode_to_offbase(1), 0);
        assert_eq!(rep, [12, 1, 4]);
        update_rep(&mut rep, repcode_to_offbase(1), 1);
        assert_eq!(rep, [1, 12, 4]);
    }

    #[test]
    fn select_encoding_type_matches_rle_and_small_basic_rules() {
        let prev = FseCTables::new_default().unwrap();
        let mut repeat = FseRepeat::Valid;
        let count_two = [2u32, 0, 0, 0];

        let selected = select_encoding_type(
            &mut repeat,
            &count_two,
            0,
            2,
            2,
            seq_tables::LL_FSE_LOG,
            &prev.lit_length,
            &seq_tables::LL_DEFAULT_NORM,
            seq_tables::LL_DEFAULT_NORM_LOG,
            DefaultPolicy::Allowed,
        )
        .unwrap();

        assert_eq!(selected, SymbolEncodingType::Basic);
        assert_eq!(repeat, FseRepeat::None);

        let count_three = [3u32, 0, 0, 0];
        let selected = select_encoding_type(
            &mut repeat,
            &count_three,
            0,
            3,
            3,
            seq_tables::LL_FSE_LOG,
            &prev.lit_length,
            &seq_tables::LL_DEFAULT_NORM,
            seq_tables::LL_DEFAULT_NORM_LOG,
            DefaultPolicy::Allowed,
        )
        .unwrap();

        assert_eq!(selected, SymbolEncodingType::Rle);
    }

    #[test]
    fn confirmed_block_invalidates_valid_offset_repeat_like_reference() {
        let mut tables = FseCTables::new_default().unwrap();
        tables.offset_bits_repeat_mode = FseRepeat::Valid;

        tables.invalidate_offset_repeat_if_valid();

        assert_eq!(tables.offset_bits_repeat_mode, FseRepeat::Check);

        tables.invalidate_offset_repeat_if_valid();

        assert_eq!(tables.offset_bits_repeat_mode, FseRepeat::Check);
    }

    #[test]
    fn write_sequence_count_uses_reference_size_classes() {
        let mut dst = [0u8; 3];

        assert_eq!(write_sequence_count(&mut dst, 127).unwrap(), 1);
        assert_eq!(dst[0], 127);
        assert_eq!(write_sequence_count(&mut dst, 128).unwrap(), 2);
        assert_eq!(&dst[..2], &[0x80, 0x80]);
        assert_eq!(write_sequence_count(&mut dst, LONG_NB_SEQ).unwrap(), 3);
        assert_eq!(&dst[..3], &[0xFF, 0, 0]);
    }

    #[test]
    fn encode_sequences_builds_decodable_basic_sequence_block() {
        let mut ll_ctable = CTable::new();
        ll_ctable
            .build_from_norm(
                &seq_tables::LL_DEFAULT_NORM,
                seq_tables::MAX_LL as u32,
                seq_tables::LL_DEFAULT_NORM_LOG,
            )
            .unwrap();
        let mut of_ctable = CTable::new();
        of_ctable
            .build_from_norm(
                &seq_tables::OF_DEFAULT_NORM,
                seq_tables::DEFAULT_MAX_OFF as u32,
                seq_tables::OF_DEFAULT_NORM_LOG,
            )
            .unwrap();
        let mut ml_ctable = CTable::new();
        ml_ctable
            .build_from_norm(
                &seq_tables::ML_DEFAULT_NORM,
                seq_tables::MAX_ML as u32,
                seq_tables::ML_DEFAULT_NORM_LOG,
            )
            .unwrap();

        let sequences = [SeqDef {
            off_base: offset_to_offbase(1),
            lit_length: 1,
            ml_base: 1,
        }];
        let ll_codes = [ll_code(1)];
        let of_codes = [2];
        let ml_codes = [ml_code(1)];
        let mut seq_stream = [0u8; 32];
        let seq_size = encode_sequences(
            &mut seq_stream,
            &ml_ctable,
            &ml_codes,
            &of_ctable,
            &of_codes,
            &ll_ctable,
            &ll_codes,
            &sequences,
            1,
            false,
        )
        .unwrap();

        let mut frame = [0u8; 128];
        let params = super::super::Parameters::default();
        let mut op = super::super::write_frame_header(&mut frame, &params, None, 0).unwrap();
        let block_header = op;
        op += crate::frame::ZSTD_BLOCKHEADERSIZE;
        let block_start = op;
        op += super::super::literals::compress_rle_literals_block(&mut frame[op..], b"a").unwrap();
        frame[op] = 1;
        op += 1;
        frame[op] = 0;
        op += 1;
        frame[op..op + seq_size].copy_from_slice(&seq_stream[..seq_size]);
        op += seq_size;
        super::super::write_block_header(
            &mut frame[block_header..],
            true,
            2,
            (op - block_start) as u32,
        )
        .unwrap();

        let mut decoded = [0u8; 8];
        let mut workspace = [0u8; ZSTD_BLOCKSIZE_MAX];
        let decoded_size = crate::decompress(&mut decoded, &frame[..op], &mut workspace).unwrap();
        assert_eq!(decoded_size, 5);
        assert_eq!(&decoded[..decoded_size], b"aaaaa");
    }

    #[test]
    fn encode_sequence_section_builds_decodable_basic_sequence_block() {
        let mut sequences = [SeqDef::default(); 1];
        let mut ll = [0u8; 1];
        let mut ml = [0u8; 1];
        let mut of = [0u8; 1];
        let mut literals = [0u8; 0];
        let mut store =
            SeqStore::new_with_literals(&mut sequences, &mut ll, &mut ml, &mut of, &mut literals)
                .unwrap();
        store.store_seq_only(1, offset_to_offbase(1), 4).unwrap();
        let prev_entropy = FseCTables::new_default().unwrap();
        let mut next_entropy = FseCTables::new_default().unwrap();
        let mut count_workspace = [0u32; seq_tables::MAX_SEQ + 1];
        let mut hist_workspace = [0u32; super::hist::HIST_WKSP_SIZE_U32];
        let mut seq_section = [0u8; 64];

        let seq_size = encode_sequence_section(
            &mut seq_section,
            &mut store,
            &prev_entropy,
            &mut next_entropy,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();

        assert_eq!(&seq_section[..2], &[1, 0]);
        let mut frame = [0u8; 128];
        let params = super::super::Parameters::default();
        let mut op = super::super::write_frame_header(&mut frame, &params, None, 0).unwrap();
        let block_header = op;
        op += crate::frame::ZSTD_BLOCKHEADERSIZE;
        let block_start = op;
        op += super::super::literals::compress_rle_literals_block(&mut frame[op..], b"a").unwrap();
        frame[op..op + seq_size].copy_from_slice(&seq_section[..seq_size]);
        op += seq_size;
        super::super::write_block_header(
            &mut frame[block_header..],
            true,
            2,
            (op - block_start) as u32,
        )
        .unwrap();

        let mut decoded = [0u8; 8];
        let mut workspace = [0u8; crate::frame::ZSTD_BLOCKSIZE_MAX];
        let decoded_size = crate::decompress(&mut decoded, &frame[..op], &mut workspace).unwrap();
        assert_eq!(decoded_size, 5);
        assert_eq!(&decoded[..decoded_size], b"aaaaa");
    }
}
