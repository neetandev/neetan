use super::{ErrorCode, Result, block, context::DContext, fse, seq};

/// Loads the table of one code from a dictionary and returns its size.
pub(super) fn load_dictionary_sequence_table(
    table: &mut seq::SeqTable,
    table_default: &mut bool,
    src: &[u8],
    spec: SequenceTableSpec,
) -> Result<usize> {
    let ncount = fse::read_ncount(src, spec.max_symbol as u32)
        .map_err(|_| ErrorCode::DictionaryCorrupted)?;
    if ncount.max_symbol_value as usize > spec.max_symbol || ncount.table_log > spec.max_log {
        return Err(ErrorCode::DictionaryCorrupted);
    }
    table
        .build(
            &ncount.normalized_counter,
            ncount.max_symbol_value as usize,
            spec.base_value,
            spec.nb_additional_bits,
            ncount.table_log,
        )
        .map_err(|_| ErrorCode::DictionaryCorrupted)?;
    *table_default = false;
    Ok(ncount.bytes_read)
}

/// Reads the number of sequences and the three tables.
pub(super) fn decode_sequence_headers(
    dctx: &mut DContext,
    src: &[u8],
) -> Result<block::SequenceHeader> {
    let sequence_header = block::decode_sequence_count(src)?;
    if sequence_header.nb_seq == 0 {
        return Ok(sequence_header);
    }

    let mut ip = sequence_header.bytes_read;
    if ip >= src.len() {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let modes = src[ip];
    if (modes & 3) != 0 {
        return Err(ErrorCode::CorruptionDetected);
    }
    ip += 1;

    let ll_type = block::SymbolEncodingType::from_code(modes >> 6);
    let of_type = block::SymbolEncodingType::from_code(modes >> 4);
    let ml_type = block::SymbolEncodingType::from_code(modes >> 2);

    ip += build_sequence_table(
        &mut dctx.ll_table,
        &mut dctx.ll_table_default,
        ll_type,
        &src[ip..],
        SequenceTableSpec {
            max_symbol: seq::MAX_LL,
            max_log: seq::LL_FSE_LOG,
            base_value: &seq::LL_BASE,
            nb_additional_bits: &seq::LL_BITS,
        },
        dctx.fse_entropy,
    )?;
    ip += build_sequence_table(
        &mut dctx.of_table,
        &mut dctx.of_table_default,
        of_type,
        &src[ip..],
        SequenceTableSpec {
            max_symbol: seq::MAX_OFF,
            max_log: seq::OFF_FSE_LOG,
            base_value: &seq::OF_BASE,
            nb_additional_bits: &seq::OF_BITS,
        },
        dctx.fse_entropy,
    )?;
    ip += build_sequence_table(
        &mut dctx.ml_table,
        &mut dctx.ml_table_default,
        ml_type,
        &src[ip..],
        SequenceTableSpec {
            max_symbol: seq::MAX_ML,
            max_log: seq::ML_FSE_LOG,
            base_value: &seq::ML_BASE,
            nb_additional_bits: &seq::ML_BITS,
        },
        dctx.fse_entropy,
    )?;

    Ok(block::SequenceHeader {
        nb_seq: sequence_header.nb_seq,
        bytes_read: ip,
    })
}

/// Limits and values of a sequence code.
#[derive(Clone, Copy)]
pub(super) struct SequenceTableSpec {
    pub(super) max_symbol: usize,
    pub(super) max_log: u32,
    pub(super) base_value: &'static [u32],
    pub(super) nb_additional_bits: &'static [u8],
}

/// Reads the table of one code and returns its size.
fn build_sequence_table(
    table: &mut seq::SeqTable,
    table_default: &mut bool,
    encoding_type: block::SymbolEncodingType,
    src: &[u8],
    spec: SequenceTableSpec,
    repeat_allowed: bool,
) -> Result<usize> {
    match encoding_type {
        block::SymbolEncodingType::Basic => {
            *table_default = true;
            Ok(0)
        }
        block::SymbolEncodingType::Rle => {
            if src.is_empty() {
                return Err(ErrorCode::SrcSizeWrong);
            }
            let symbol = usize::from(src[0]);
            if symbol > spec.max_symbol {
                return Err(ErrorCode::CorruptionDetected);
            }
            table.build_rle(spec.base_value[symbol], spec.nb_additional_bits[symbol]);
            *table_default = false;
            Ok(1)
        }
        block::SymbolEncodingType::Compressed => {
            let ncount = fse::read_ncount(src, spec.max_symbol as u32)
                .map_err(|_| ErrorCode::CorruptionDetected)?;
            if ncount.table_log > spec.max_log {
                return Err(ErrorCode::CorruptionDetected);
            }
            table.build(
                &ncount.normalized_counter,
                ncount.max_symbol_value as usize,
                spec.base_value,
                spec.nb_additional_bits,
                ncount.table_log,
            )?;
            *table_default = false;
            Ok(ncount.bytes_read)
        }
        block::SymbolEncodingType::Repeat => {
            if !repeat_allowed {
                return Err(ErrorCode::CorruptionDetected);
            }
            Ok(0)
        }
    }
}
