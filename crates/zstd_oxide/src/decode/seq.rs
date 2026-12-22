use super::{ErrorCode, Result, fse::FSE_MIN_TABLELOG};
use crate::hash::highbit32;
pub(crate) use crate::sequence::{
    LL_BASE, LL_BITS, LL_DEFAULT_NORM, LL_DEFAULT_NORM_LOG, LL_FSE_LOG, MAX_FSE_LOG,
    MAX_FSE_TABLE_SIZE, MAX_LL, MAX_ML, MAX_OFF, MAX_SEQ, ML_BASE, ML_BITS, ML_DEFAULT_NORM,
    ML_DEFAULT_NORM_LOG, ML_FSE_LOG, OF_BASE, OF_BITS, OF_DEFAULT_NORM, OF_DEFAULT_NORM_LOG,
    OFF_FSE_LOG,
};

/// Entry of a decoding table of a sequence code.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SeqSymbol {
    pub(crate) next_state: u16,
    pub(crate) nb_additional_bits: u8,
    pub(crate) nb_bits: u8,
    pub(crate) base_value: u32,
}

/// Decoding table of a sequence code. Its states are below `1 << table_log`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SeqTable {
    pub(crate) table_log: u32,
    pub(crate) entries: [SeqSymbol; MAX_FSE_TABLE_SIZE],
}

impl SeqTable {
    /// Returns a table with a single state for the value zero.
    pub(crate) const fn new() -> Self {
        Self {
            table_log: 0,
            entries: [SeqSymbol {
                next_state: 0,
                nb_additional_bits: 0,
                nb_bits: 0,
                base_value: 0,
            }; MAX_FSE_TABLE_SIZE],
        }
    }

    /// Builds a predefined table.
    const fn predefined(
        normalized_counter: &[i16],
        base_value: &[u32],
        nb_additional_bits: &[u8],
        table_log: u32,
    ) -> Self {
        let mut table = Self::new();
        let result = table.build(
            normalized_counter,
            normalized_counter.len() - 1,
            base_value,
            nb_additional_bits,
            table_log,
        );
        assert!(result.is_ok());
        table
    }

    /// Builds the table of a code with a single symbol.
    pub(crate) const fn build_rle(&mut self, base_value: u32, nb_additional_bits: u8) {
        self.table_log = 0;
        self.entries[0] = SeqSymbol {
            next_state: 0,
            nb_additional_bits,
            nb_bits: 0,
            base_value,
        };
    }

    /// Builds the table from the normalized counts of the symbols.
    ///
    /// The table has no usable content after an error.
    pub(crate) const fn build(
        &mut self,
        normalized_counter: &[i16],
        max_symbol_value: usize,
        base_value: &[u32],
        nb_additional_bits: &[u8],
        table_log: u32,
    ) -> Result<()> {
        if max_symbol_value > MAX_SEQ
            || max_symbol_value >= normalized_counter.len()
            || max_symbol_value >= base_value.len()
            || max_symbol_value >= nb_additional_bits.len()
            || table_log < FSE_MIN_TABLELOG
            || table_log > MAX_FSE_LOG
        {
            return Err(ErrorCode::CorruptionDetected);
        }

        let table_size = 1usize << table_log;
        let table_mask = table_size - 1;
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        self.table_log = table_log;

        let mut symbol_next = [0u16; MAX_SEQ + 1];
        let mut unassigned = table_size;
        let mut spread_size = table_size;
        let mut symbol = 0;
        while symbol <= max_symbol_value {
            let normalized = normalized_counter[symbol];
            let states = normalized.unsigned_abs();
            if normalized < -1 || states as usize > unassigned {
                return Err(ErrorCode::CorruptionDetected);
            }
            unassigned -= states as usize;
            if normalized == -1 {
                spread_size -= 1;
                self.entries[spread_size].base_value = symbol as u32;
            }
            symbol_next[symbol] = states;
            symbol += 1;
        }
        if unassigned != 0 {
            return Err(ErrorCode::CorruptionDetected);
        }

        if spread_size == table_size {
            let mut spread = [0u8; MAX_FSE_TABLE_SIZE];
            let mut spread_position = 0;
            symbol = 0;
            while symbol <= max_symbol_value {
                let mut count = normalized_counter[symbol];
                while count > 0 {
                    spread[spread_position] = symbol as u8;
                    spread_position += 1;
                    count -= 1;
                }
                symbol += 1;
            }
            let mut position = 0;
            let mut idx = 0;
            while idx < table_size {
                self.entries[position].base_value = spread[idx] as u32;
                position = (position + step) & table_mask;
                idx += 1;
            }
        } else {
            let mut position = 0;
            symbol = 0;
            while symbol <= max_symbol_value {
                let mut count = normalized_counter[symbol];
                while count > 0 {
                    self.entries[position].base_value = symbol as u32;
                    position = (position + step) & table_mask;
                    while position >= spread_size {
                        position = (position + step) & table_mask;
                    }
                    count -= 1;
                }
                symbol += 1;
            }
        }

        let mut idx = 0;
        while idx < table_size {
            symbol = self.entries[idx].base_value as usize;
            let next_state = symbol_next[symbol];
            symbol_next[symbol] += 1;
            let nb_bits = table_log - highbit32(next_state as u32);
            self.entries[idx] = SeqSymbol {
                next_state: ((next_state << nb_bits) as usize - table_size) as u16,
                nb_additional_bits: nb_additional_bits[symbol],
                nb_bits: nb_bits as u8,
                base_value: base_value[symbol],
            };
            idx += 1;
        }
        Ok(())
    }
}

/// Predefined table of the literal lengths.
pub(crate) static DEFAULT_LL_TABLE: SeqTable =
    SeqTable::predefined(&LL_DEFAULT_NORM, &LL_BASE, &LL_BITS, LL_DEFAULT_NORM_LOG);
/// Predefined table of the match lengths.
pub(crate) static DEFAULT_ML_TABLE: SeqTable =
    SeqTable::predefined(&ML_DEFAULT_NORM, &ML_BASE, &ML_BITS, ML_DEFAULT_NORM_LOG);
/// Predefined table of the offsets.
pub(crate) static DEFAULT_OF_TABLE: SeqTable =
    SeqTable::predefined(&OF_DEFAULT_NORM, &OF_BASE, &OF_BITS, OF_DEFAULT_NORM_LOG);
