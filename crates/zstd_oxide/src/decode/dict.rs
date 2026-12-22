use super::{
    ErrorCode, Result,
    context::{DContext, DecodeDictionary},
    huf, seq,
    seq_tables::{SequenceTableSpec, load_dictionary_sequence_table},
};
use crate::{
    endian::read_le32,
    frame::{ZSTD_FRAMEIDSIZE, ZSTD_MAGIC_DICTIONARY},
};

/// Copies the state of `ddict` and returns its content.
pub(super) fn load_prepared_dictionary<'dict>(
    dctx: &mut DContext,
    ddict: &DecodeDictionary<'dict>,
) -> &'dict [u8] {
    dctx.dict_id = ddict.dict_id;
    dctx.fse_entropy = ddict.fse_entropy;
    dctx.rep = ddict.rep;
    dctx.lit_entropy = ddict.lit_entropy;
    dctx.huf_table = ddict.huf_table.clone();
    dctx.ll_table = ddict.ll_table.clone();
    dctx.of_table = ddict.of_table.clone();
    dctx.ml_table = ddict.ml_table.clone();
    dctx.ll_table_default = ddict.ll_table_default;
    dctx.of_table_default = ddict.of_table_default;
    dctx.ml_table_default = ddict.ml_table_default;
    ddict.dict_content
}

/// Loads a raw or full dictionary and returns its content.
pub(super) fn load_dictionary<'a>(dctx: &mut DContext, dict: &'a [u8]) -> Result<&'a [u8]> {
    if dict.len() < 8 {
        return Ok(dict);
    }
    let magic = read_le32(dict).map_err(|_| ErrorCode::DictionaryCorrupted)?;
    if magic != ZSTD_MAGIC_DICTIONARY {
        return Ok(dict);
    }
    if dict.len() <= 8 {
        return Err(ErrorCode::DictionaryCorrupted);
    }

    dctx.dict_id =
        read_le32(&dict[ZSTD_FRAMEIDSIZE..]).map_err(|_| ErrorCode::DictionaryCorrupted)?;
    let entropy_size = load_dictionary_entropy(dctx, dict)?;
    dctx.lit_entropy = true;
    dctx.fse_entropy = true;
    Ok(&dict[entropy_size..])
}

/// Loads the tables and offsets of a full dictionary and returns the position of its content.
pub(super) fn load_dictionary_entropy(dctx: &mut DContext, dict: &[u8]) -> Result<usize> {
    let mut ip = 8usize;

    let mut huf_table = huf::DTable::X2(huf::DTableX2::new());
    let h_size = match &mut huf_table {
        huf::DTable::X1(_) => unreachable!(),
        huf::DTable::X2(table) => huf::read_dtable_x2_into(table, &dict[ip..])
            .map_err(|_| ErrorCode::DictionaryCorrupted)?,
    };
    ip = ip
        .checked_add(h_size)
        .ok_or(ErrorCode::DictionaryCorrupted)?;
    if ip > dict.len() {
        return Err(ErrorCode::DictionaryCorrupted);
    }
    dctx.huf_table = Some(huf_table);

    let of_size = load_dictionary_sequence_table(
        &mut dctx.of_table,
        &mut dctx.of_table_default,
        &dict[ip..],
        SequenceTableSpec {
            max_symbol: seq::MAX_OFF,
            max_log: seq::OFF_FSE_LOG,
            base_value: &seq::OF_BASE,
            nb_additional_bits: &seq::OF_BITS,
        },
    )?;
    ip = ip
        .checked_add(of_size)
        .ok_or(ErrorCode::DictionaryCorrupted)?;
    let ml_size = load_dictionary_sequence_table(
        &mut dctx.ml_table,
        &mut dctx.ml_table_default,
        &dict[ip..],
        SequenceTableSpec {
            max_symbol: seq::MAX_ML,
            max_log: seq::ML_FSE_LOG,
            base_value: &seq::ML_BASE,
            nb_additional_bits: &seq::ML_BITS,
        },
    )?;
    ip = ip
        .checked_add(ml_size)
        .ok_or(ErrorCode::DictionaryCorrupted)?;
    let ll_size = load_dictionary_sequence_table(
        &mut dctx.ll_table,
        &mut dctx.ll_table_default,
        &dict[ip..],
        SequenceTableSpec {
            max_symbol: seq::MAX_LL,
            max_log: seq::LL_FSE_LOG,
            base_value: &seq::LL_BASE,
            nb_additional_bits: &seq::LL_BITS,
        },
    )?;
    ip = ip
        .checked_add(ll_size)
        .ok_or(ErrorCode::DictionaryCorrupted)?;

    let rep_end = ip.checked_add(12).ok_or(ErrorCode::DictionaryCorrupted)?;
    if rep_end > dict.len() {
        return Err(ErrorCode::DictionaryCorrupted);
    }
    let dict_content_size = dict.len() - rep_end;
    for rep in &mut dctx.rep {
        let value = read_le32(&dict[ip..]).map_err(|_| ErrorCode::DictionaryCorrupted)? as usize;
        if value == 0 || value > dict_content_size {
            return Err(ErrorCode::DictionaryCorrupted);
        }
        *rep = value;
        ip += 4;
    }

    Ok(ip)
}
