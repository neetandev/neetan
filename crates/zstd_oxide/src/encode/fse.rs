use super::bitstream::BitCStream;
use crate::{ErrorCode, Result, endian::write_le16, hash::highbit32};

/// Smallest table log.
pub(super) const FSE_MIN_TABLELOG: u32 = 5;
/// Largest table log.
pub(super) const FSE_MAX_TABLELOG: u32 = 12;
/// Table log that a caller selects with 0.
pub(super) const FSE_DEFAULT_TABLELOG: u32 = 11;
/// Largest symbol.
pub(super) const FSE_MAX_SYMBOL_VALUE: usize = 255;
/// Number of states of the largest table.
pub(super) const FSE_MAX_TABLESIZE: usize = 1 << FSE_MAX_TABLELOG;
/// Upper bound of the size of a table header.
pub(super) const FSE_NCOUNTBOUND: usize = 512;

/// Values that calculate the next state for a symbol.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct SymbolCompressionTransform {
    delta_find_state: i32,
    delta_nb_bits: u32,
}

/// Encoding table of an FSE stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CTable {
    table_log: u16,
    max_symbol_value: u16,
    state_table: [u16; FSE_MAX_TABLESIZE],
    symbol_tt: [SymbolCompressionTransform; FSE_MAX_SYMBOL_VALUE + 1],
}

impl CTable {
    /// Returns an empty table.
    pub(super) const fn new() -> Self {
        Self {
            table_log: 0,
            max_symbol_value: 0,
            state_table: [0; FSE_MAX_TABLESIZE],
            symbol_tt: [SymbolCompressionTransform {
                delta_find_state: 0,
                delta_nb_bits: 0,
            }; FSE_MAX_SYMBOL_VALUE + 1],
        }
    }

    /// Builds the table of a single symbol.
    pub(super) fn build_rle(&mut self, symbol_value: u8) {
        self.table_log = 0;
        self.max_symbol_value = u16::from(symbol_value);
        self.state_table[0] = 0;
        self.state_table[1] = 0;
        self.symbol_tt[usize::from(symbol_value)] = SymbolCompressionTransform {
            delta_find_state: 0,
            delta_nb_bits: 0,
        };
    }

    /// Builds the table for normalized counts.
    pub(super) fn build_from_norm(
        &mut self,
        normalized_counter: &[i16],
        max_symbol_value: u32,
        table_log: u32,
    ) -> Result<()> {
        if max_symbol_value as usize > FSE_MAX_SYMBOL_VALUE {
            return Err(ErrorCode::MaxSymbolValueTooLarge);
        }
        if table_log > FSE_MAX_TABLELOG {
            return Err(ErrorCode::TableLogTooLarge);
        }
        let max_sv1 = max_symbol_value as usize + 1;
        if normalized_counter.len() < max_sv1 {
            return Err(ErrorCode::MaxSymbolValueTooLarge);
        }

        let table_size = 1usize << table_log;
        let table_mask = table_size - 1;
        let step = table_step(table_size);
        let mut cumul = [0u16; FSE_MAX_SYMBOL_VALUE + 2];
        let mut table_symbol = [0u8; FSE_MAX_TABLESIZE];
        let mut high_threshold = table_size - 1;

        self.table_log = table_log as u16;
        self.max_symbol_value = max_symbol_value as u16;
        self.state_table[..table_size].fill(0);
        self.symbol_tt[..max_sv1].fill(SymbolCompressionTransform::default());

        cumul[0] = 0;
        for symbol in 1..=max_sv1 {
            match normalized_counter[symbol - 1] {
                -1 => {
                    cumul[symbol] = cumul[symbol - 1] + 1;
                    table_symbol[high_threshold] = (symbol - 1) as u8;
                    high_threshold = high_threshold.saturating_sub(1);
                }
                count if count >= 0 => {
                    cumul[symbol] = cumul[symbol - 1] + count as u16;
                }
                _ => return Err(ErrorCode::Generic),
            }
        }
        cumul[max_sv1] = (table_size + 1) as u16;

        if high_threshold == table_size - 1 {
            let mut spread = [0u8; FSE_MAX_TABLESIZE];
            let mut pos = 0usize;
            for (symbol, &count) in normalized_counter.iter().take(max_sv1).enumerate() {
                for slot in &mut spread[pos..pos + count as usize] {
                    *slot = symbol as u8;
                }
                pos += count as usize;
            }
            if pos != table_size {
                return Err(ErrorCode::Generic);
            }

            let mut position = 0usize;
            for spread_pos in (0..table_size).step_by(2) {
                table_symbol[position] = spread[spread_pos];
                table_symbol[(position + step) & table_mask] = spread[spread_pos + 1];
                position = (position + 2 * step) & table_mask;
            }
            if position != 0 {
                return Err(ErrorCode::Generic);
            }
        } else {
            let mut position = 0usize;
            for (symbol, &freq) in normalized_counter.iter().take(max_sv1).enumerate() {
                for _ in 0..freq {
                    table_symbol[position] = symbol as u8;
                    position = (position + step) & table_mask;
                    while position > high_threshold {
                        position = (position + step) & table_mask;
                    }
                }
            }
            if position != 0 {
                return Err(ErrorCode::Generic);
            }
        }

        for (u, &symbol) in table_symbol.iter().take(table_size).enumerate() {
            let symbol = usize::from(symbol);
            let idx = usize::from(cumul[symbol]);
            self.state_table[idx] = (table_size + u) as u16;
            cumul[symbol] += 1;
        }

        let mut total = 0usize;
        for (symbol, &count) in normalized_counter.iter().take(max_sv1).enumerate() {
            match count {
                0 => {
                    self.symbol_tt[symbol].delta_nb_bits =
                        ((table_log + 1) << 16).wrapping_sub(table_size as u32);
                }
                -1 | 1 => {
                    self.symbol_tt[symbol].delta_nb_bits =
                        (table_log << 16).wrapping_sub(table_size as u32);
                    self.symbol_tt[symbol].delta_find_state = total as i32 - 1;
                    total += 1;
                }
                count if count > 1 => {
                    let count = count as u32;
                    let max_bits_out = table_log - highbit32(count - 1);
                    let min_state_plus = count << max_bits_out;
                    self.symbol_tt[symbol].delta_nb_bits =
                        (max_bits_out << 16).wrapping_sub(min_state_plus);
                    self.symbol_tt[symbol].delta_find_state = total as i32 - count as i32;
                    total += count as usize;
                }
                _ => return Err(ErrorCode::Generic),
            }
        }

        Ok(())
    }

    /// Returns the table log.
    pub(super) const fn table_log(&self) -> u32 {
        self.table_log as u32
    }

    /// Returns the largest symbol.
    pub(super) const fn max_symbol_value(&self) -> u32 {
        self.max_symbol_value as u32
    }

    /// Returns the cost of a symbol in bits, scaled by `1 << accuracy_log`.
    pub(super) fn bit_cost(&self, symbol_value: u32, accuracy_log: u32) -> Result<u32> {
        if symbol_value > self.max_symbol_value() {
            return Err(ErrorCode::MaxSymbolValueTooLarge);
        }
        let transform = self.symbol_tt[symbol_value as usize];
        let min_nb_bits = transform.delta_nb_bits >> 16;
        let threshold = (min_nb_bits + 1) << 16;
        let table_size = 1u32 << self.table_log();
        let delta_from_threshold = threshold - (transform.delta_nb_bits + table_size);
        let normalized_delta_from_threshold =
            (delta_from_threshold << accuracy_log) >> self.table_log();
        let bit_multiplier = 1 << accuracy_log;
        Ok((min_nb_bits + 1) * bit_multiplier - normalized_delta_from_threshold)
    }
}

/// State of an FSE encoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CState {
    value: usize,
    state_log: u32,
}

impl CState {
    /// Returns the first state of a table.
    pub(super) fn init(table: &CTable) -> Self {
        let table_log = table.table_log();
        Self {
            value: 1usize << table_log,
            state_log: table_log,
        }
    }

    /// Returns the first state for the first symbol, which needs no bits.
    pub(super) fn init2(table: &CTable, symbol: u8) -> Result<Self> {
        let mut state = Self::init(table);
        let transform = table
            .symbol_tt
            .get(usize::from(symbol))
            .ok_or(ErrorCode::MaxSymbolValueTooLarge)?;
        let nb_bits_out = (transform.delta_nb_bits + (1 << 15)) >> 16;
        let value = (nb_bits_out << 16).wrapping_sub(transform.delta_nb_bits);
        let idx = checked_state_index(value as usize >> nb_bits_out, transform.delta_find_state)?;
        state.value = usize::from(*table.state_table.get(idx).ok_or(ErrorCode::Generic)?);
        Ok(state)
    }

    /// Adds the bits of the state and continues with the state for `symbol`.
    pub(super) fn encode_symbol(
        &mut self,
        bit_c: &mut BitCStream<'_>,
        table: &CTable,
        symbol: u8,
    ) -> Result<()> {
        if u32::from(symbol) > table.max_symbol_value() {
            return Err(ErrorCode::MaxSymbolValueTooLarge);
        }
        let transform = table.symbol_tt[usize::from(symbol)];
        let nb_bits_out = ((self.value as u32).wrapping_add(transform.delta_nb_bits)) >> 16;
        bit_c.add_bits(self.value, nb_bits_out);
        let idx = checked_state_index(self.value >> nb_bits_out, transform.delta_find_state)?;
        self.value = usize::from(*table.state_table.get(idx).ok_or(ErrorCode::Generic)?);
        Ok(())
    }

    /// Writes the last state.
    pub(super) fn flush(&self, bit_c: &mut BitCStream<'_>) {
        bit_c.add_bits(self.value, self.state_log);
        bit_c.flush_bits();
    }
}

/// Compresses `src` with two interleaved states, or returns 0 when `dst` is too small.
pub(super) fn compress_using_ctable(dst: &mut [u8], src: &[u8], table: &CTable) -> Result<usize> {
    if src.len() <= 2 {
        return Ok(0);
    }

    let mut bit_c = BitCStream::new(dst)?;
    let mut ip = src.len();

    let mut state1;
    let mut state2;
    if src.len() & 1 != 0 {
        ip -= 1;
        state1 = CState::init2(table, src[ip])?;
        ip -= 1;
        state2 = CState::init2(table, src[ip])?;
        ip -= 1;
        state1.encode_symbol(&mut bit_c, table, src[ip])?;
        bit_c.flush_bits();
    } else {
        ip -= 1;
        state2 = CState::init2(table, src[ip])?;
        ip -= 1;
        state1 = CState::init2(table, src[ip])?;
    }

    let src_size = src.len() - 2;
    if usize::BITS > FSE_MAX_TABLELOG * 4 + 7 && src_size & 2 != 0 {
        ip -= 1;
        state2.encode_symbol(&mut bit_c, table, src[ip])?;
        ip -= 1;
        state1.encode_symbol(&mut bit_c, table, src[ip])?;
        bit_c.flush_bits();
    }

    while ip > 0 {
        ip -= 1;
        state2.encode_symbol(&mut bit_c, table, src[ip])?;

        if usize::BITS < FSE_MAX_TABLELOG * 2 + 7 {
            bit_c.flush_bits();
        }

        ip -= 1;
        state1.encode_symbol(&mut bit_c, table, src[ip])?;

        if usize::BITS > FSE_MAX_TABLELOG * 4 + 7 {
            ip -= 1;
            state2.encode_symbol(&mut bit_c, table, src[ip])?;
            ip -= 1;
            state1.encode_symbol(&mut bit_c, table, src[ip])?;
        }

        bit_c.flush_bits();
    }

    state2.flush(&mut bit_c);
    state1.flush(&mut bit_c);
    bit_c.close()
}

/// Returns the table log for a source.
pub(super) fn optimal_table_log(max_table_log: u32, src_size: usize, max_symbol_value: u32) -> u32 {
    optimal_table_log_internal(max_table_log, src_size, max_symbol_value, 2)
}

/// Returns the table log for a source, reduced by `minus` for small sources.
pub(super) fn optimal_table_log_internal(
    max_table_log: u32,
    src_size: usize,
    max_symbol_value: u32,
    minus: u32,
) -> u32 {
    let max_bits_src = highbit32((src_size - 1) as u32).saturating_sub(minus);
    let mut table_log = max_table_log;
    let min_bits = min_table_log(src_size, max_symbol_value);
    if table_log == 0 {
        table_log = FSE_DEFAULT_TABLELOG;
    }
    if max_bits_src < table_log {
        table_log = max_bits_src;
    }
    if min_bits > table_log {
        table_log = min_bits;
    }
    table_log.clamp(FSE_MIN_TABLELOG, FSE_MAX_TABLELOG)
}

/// Scales the counts to a sum of `1 << table_log` and returns the table log, or 0 for one symbol.
pub(super) fn normalize_count(
    normalized_counter: &mut [i16],
    mut table_log: u32,
    count: &[u32],
    total: usize,
    max_symbol_value: u32,
    use_low_prob_count: bool,
) -> Result<u32> {
    if table_log == 0 {
        table_log = FSE_DEFAULT_TABLELOG;
    }
    if table_log < FSE_MIN_TABLELOG {
        return Err(ErrorCode::Generic);
    }
    if table_log > FSE_MAX_TABLELOG {
        return Err(ErrorCode::TableLogTooLarge);
    }
    if table_log < min_table_log(total, max_symbol_value) {
        return Err(ErrorCode::Generic);
    }

    let max_sv1 = max_symbol_value as usize + 1;
    if normalized_counter.len() < max_sv1 || count.len() < max_sv1 {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }

    /// Fractions that round a small probability up.
    const RTB_TABLE: [u32; 8] = [
        0, 473_195, 504_333, 520_860, 550_000, 700_000, 750_000, 830_000,
    ];

    let low_prob_count = if use_low_prob_count { -1 } else { 1 };
    let scale = 62 - table_log;
    let step = (1u64 << 62) / total as u64;
    let v_step = 1u64 << (scale - 20);
    let mut still_to_distribute = 1i32 << table_log;
    let mut largest = 0usize;
    let mut largest_p = 0i16;
    let low_threshold = (total >> table_log) as u32;

    for symbol in 0..max_sv1 {
        if count[symbol] as usize == total {
            return Ok(0);
        }
        if count[symbol] == 0 {
            normalized_counter[symbol] = 0;
            continue;
        }
        if count[symbol] <= low_threshold {
            normalized_counter[symbol] = low_prob_count;
            still_to_distribute -= 1;
        } else {
            let mut proba = ((u64::from(count[symbol]) * step) >> scale) as i16;
            if proba < 8 {
                let rest_to_beat = v_step * u64::from(RTB_TABLE[proba as usize]);
                proba += i16::from(
                    u64::from(count[symbol]) * step - ((proba as u64) << scale) > rest_to_beat,
                );
            }
            if proba > largest_p {
                largest_p = proba;
                largest = symbol;
            }
            normalized_counter[symbol] = proba;
            still_to_distribute -= i32::from(proba);
        }
    }

    if -still_to_distribute >= i32::from(normalized_counter[largest] >> 1) {
        normalize_m2(
            normalized_counter,
            table_log,
            count,
            total,
            max_symbol_value,
            low_prob_count,
        )?;
    } else {
        normalized_counter[largest] += still_to_distribute as i16;
    }

    Ok(table_log)
}

/// Writes a table header and returns its size.
pub(super) fn write_ncount(
    dst: &mut [u8],
    normalized_counter: &[i16],
    max_symbol_value: u32,
    table_log: u32,
) -> Result<usize> {
    if table_log > FSE_MAX_TABLELOG {
        return Err(ErrorCode::TableLogTooLarge);
    }
    if table_log < FSE_MIN_TABLELOG {
        return Err(ErrorCode::Generic);
    }
    write_ncount_generic(dst, normalized_counter, max_symbol_value, table_log)
}

/// Writes a table header and returns its size.
fn write_ncount_generic(
    dst: &mut [u8],
    normalized_counter: &[i16],
    max_symbol_value: u32,
    table_log: u32,
) -> Result<usize> {
    let table_size = 1i32 << table_log;
    let mut remaining = table_size + 1;
    let mut threshold = table_size;
    let mut nb_bits = table_log as i32 + 1;
    let mut bit_stream = 0u32;
    let mut bit_count = 0i32;
    let mut symbol = 0usize;
    let alphabet_size = max_symbol_value as usize + 1;
    let mut previous_is0 = false;
    let mut op = 0usize;

    if normalized_counter.len() < alphabet_size {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }

    bit_stream += (table_log - FSE_MIN_TABLELOG) << bit_count;
    bit_count += 4;

    while symbol < alphabet_size && remaining > 1 {
        if previous_is0 {
            let mut start = symbol;
            while symbol < alphabet_size && normalized_counter[symbol] == 0 {
                symbol += 1;
            }
            if symbol == alphabet_size {
                break;
            }
            while symbol >= start + 24 {
                start += 24;
                bit_stream += 0xFFFFu32 << bit_count;
                write_u16_bits(dst, &mut op, bit_stream)?;
                bit_stream >>= 16;
            }
            while symbol >= start + 3 {
                start += 3;
                bit_stream += 3u32 << bit_count;
                bit_count += 2;
            }
            bit_stream += ((symbol - start) as u32) << bit_count;
            bit_count += 2;
            if bit_count > 16 {
                write_u16_bits(dst, &mut op, bit_stream)?;
                bit_stream >>= 16;
                bit_count -= 16;
            }
        }

        let mut count = i32::from(normalized_counter[symbol]);
        symbol += 1;
        let max = (2 * threshold - 1) - remaining;
        remaining -= if count < 0 { -count } else { count };
        count += 1;
        if count >= threshold {
            count += max;
        }
        bit_stream += (count as u32) << bit_count;
        bit_count += nb_bits;
        bit_count -= i32::from(count < max);
        previous_is0 = count == 1;
        if remaining < 1 {
            return Err(ErrorCode::Generic);
        }
        while remaining < threshold {
            nb_bits -= 1;
            threshold >>= 1;
        }

        if bit_count > 16 {
            write_u16_bits(dst, &mut op, bit_stream)?;
            bit_stream >>= 16;
            bit_count -= 16;
        }
    }

    if remaining != 1 {
        return Err(ErrorCode::Generic);
    }

    write_u16_at(dst, op, bit_stream)?;
    op += ((bit_count + 7) / 8) as usize;
    Ok(op)
}

/// Scales counts for which the simple method leaves too little for the largest symbol.
fn normalize_m2(
    norm: &mut [i16],
    table_log: u32,
    count: &[u32],
    mut total: usize,
    max_symbol_value: u32,
    low_prob_count: i16,
) -> Result<()> {
    /// Mark of a symbol without a normalized count.
    const NOT_YET_ASSIGNED: i16 = -2;

    let max_sv1 = max_symbol_value as usize + 1;
    let mut distributed = 0u32;
    let low_threshold = (total >> table_log) as u32;
    let mut low_one = ((total * 3) >> (table_log + 1)) as u32;

    for symbol in 0..max_sv1 {
        if count[symbol] == 0 {
            norm[symbol] = 0;
            continue;
        }
        if count[symbol] <= low_threshold {
            norm[symbol] = low_prob_count;
            distributed += 1;
            total -= count[symbol] as usize;
            continue;
        }
        if count[symbol] <= low_one {
            norm[symbol] = 1;
            distributed += 1;
            total -= count[symbol] as usize;
            continue;
        }
        norm[symbol] = NOT_YET_ASSIGNED;
    }

    let mut to_distribute = (1u32 << table_log) - distributed;
    if to_distribute == 0 {
        return Ok(());
    }

    if total / to_distribute as usize > low_one as usize {
        low_one = ((total * 3) / (to_distribute as usize * 2)) as u32;
        for symbol in 0..max_sv1 {
            if norm[symbol] == NOT_YET_ASSIGNED && count[symbol] <= low_one {
                norm[symbol] = 1;
                distributed += 1;
                total -= count[symbol] as usize;
            }
        }
        to_distribute = (1u32 << table_log) - distributed;
    }

    if distributed == max_symbol_value + 1 {
        let mut max_v = 0usize;
        let mut max_c = 0u32;
        for (symbol, &value) in count.iter().take(max_sv1).enumerate() {
            if value > max_c {
                max_v = symbol;
                max_c = value;
            }
        }
        norm[max_v] += to_distribute as i16;
        return Ok(());
    }

    if total == 0 {
        let mut symbol = 0usize;
        while to_distribute > 0 {
            if norm[symbol] > 0 {
                to_distribute -= 1;
                norm[symbol] += 1;
            }
            symbol = (symbol + 1) % max_sv1;
        }
        return Ok(());
    }

    let v_step_log = 62 - table_log;
    let mid = (1u64 << (v_step_log - 1)) - 1;
    let r_step = (((1u64 << v_step_log) * u64::from(to_distribute)) + mid) / total as u64;
    let mut tmp_total = mid;
    for symbol in 0..max_sv1 {
        if norm[symbol] == NOT_YET_ASSIGNED {
            let end = tmp_total + u64::from(count[symbol]) * r_step;
            let start_weight = (tmp_total >> v_step_log) as u32;
            let end_weight = (end >> v_step_log) as u32;
            let weight = end_weight - start_weight;
            if weight < 1 {
                return Err(ErrorCode::Generic);
            }
            norm[symbol] = weight as i16;
            tmp_total = end;
        }
    }

    Ok(())
}

/// Returns the smallest table log that holds the symbols of a source.
fn min_table_log(src_size: usize, max_symbol_value: u32) -> u32 {
    let min_bits_src = highbit32(src_size as u32) + 1;
    let min_bits_symbols = highbit32(max_symbol_value) + 2;
    min_bits_src.min(min_bits_symbols)
}

/// Returns the index of the next state.
fn checked_state_index(value: usize, delta_find_state: i32) -> Result<usize> {
    let index = value as isize + delta_find_state as isize;
    if index < 0 {
        return Err(ErrorCode::Generic);
    }
    Ok(index as usize)
}

/// Writes 16 bits at `op` and advances `op`.
fn write_u16_bits(dst: &mut [u8], op: &mut usize, value: u32) -> Result<()> {
    let tail = dst.get_mut(*op..).ok_or(ErrorCode::DstSizeTooSmall)?;
    write_le16(tail, value as u16)?;
    *op += 2;
    Ok(())
}

/// Writes 16 bits at `op`.
fn write_u16_at(dst: &mut [u8], op: usize, value: u32) -> Result<()> {
    let tail = dst.get_mut(op..).ok_or(ErrorCode::DstSizeTooSmall)?;
    write_le16(tail, value as u16)
}

/// Returns the distance of successive symbols in a table.
fn table_step(table_size: usize) -> usize {
    (table_size >> 1) + (table_size >> 3) + 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_ncount_readable_by_decoder() {
        let norm = [12, 8, 7, 5];
        let mut header = [0u8; FSE_NCOUNTBOUND];

        let written = write_ncount(&mut header, &norm, 3, 5).unwrap();

        let decoded = crate::decode::fse::read_ncount(&header[..written], 3).unwrap();
        assert_eq!(decoded.table_log, 5);
        assert_eq!(decoded.max_symbol_value, 3);
        assert_eq!(&decoded.normalized_counter[..4], &norm);
    }

    #[test]
    fn normalized_counts_round_trip_through_ncount() {
        let counts = [41, 19, 17, 13, 7, 3];
        let mut norm = [0i16; FSE_MAX_SYMBOL_VALUE + 1];
        let mut header = [0u8; FSE_NCOUNTBOUND];

        let table_log = normalize_count(&mut norm, 6, &counts, 100, 5, false).unwrap();
        let written = write_ncount(&mut header, &norm, 5, table_log).unwrap();

        let decoded = crate::decode::fse::read_ncount(&header[..written], 5).unwrap();
        assert_eq!(decoded.table_log, table_log);
        assert_eq!(decoded.max_symbol_value, 5);
        assert_eq!(&decoded.normalized_counter[..6], &norm[..6]);
    }

    #[test]
    fn huf_weight_ncount_round_trips_with_unknown_max_symbol() {
        let norm = [0, 2, 5, 1, 8, 14, 2];
        let mut header = [0u8; FSE_NCOUNTBOUND];

        let written = write_ncount(&mut header, &norm, 6, 5).unwrap();

        let decoded =
            crate::decode::fse::read_ncount(&header[..written], FSE_MAX_SYMBOL_VALUE as u32)
                .unwrap();
        assert_eq!(decoded.bytes_read, written);
        assert_eq!(decoded.table_log, 5);
        assert_eq!(decoded.max_symbol_value, 6);
        assert_eq!(&decoded.normalized_counter[..7], &norm);
    }

    #[test]
    fn compress_using_ctable_round_trips_through_decoder() {
        let norm = [12, 8, 7, 5];
        let mut ctable = CTable::new();
        ctable.build_from_norm(&norm, 3, 5).unwrap();

        let src = [0, 1, 2, 3, 0, 0, 1, 2, 0, 3, 1, 0, 2, 2, 0, 1, 3, 0, 1, 0];
        let mut compressed = [0u8; 64];
        let c_size = compress_using_ctable(&mut compressed, &src, &ctable).unwrap();

        let mut ncount = crate::decode::fse::NCount {
            normalized_counter: [0; crate::decode::fse::FSE_MAX_SYMBOL_VALUE + 1],
            max_symbol_value: 3,
            table_log: 5,
            bytes_read: 0,
        };
        ncount.normalized_counter[..4].copy_from_slice(&norm);
        let dtable = crate::decode::fse::build_dtable(&ncount).unwrap();
        let mut decoded = [0u8; 32];
        let decoded_size = crate::decode::fse::decompress_using_dtable(
            &mut decoded,
            &compressed[..c_size],
            &dtable,
        )
        .unwrap();

        assert_eq!(decoded_size, src.len());
        assert_eq!(&decoded[..decoded_size], &src);
    }

    #[test]
    fn compress_using_ctable_matches_reference_small_huf_weight_shape() {
        let norm = [0, 2, 5, 1, 8, 14, 2];
        let mut ctable = CTable::new();
        ctable.build_from_norm(&norm, 6, 5).unwrap();

        let mut src = [0u8; 179];
        let mut pos = 0usize;
        for (symbol, count) in [(1, 10), (2, 29), (3, 1), (4, 50), (5, 80), (6, 9)] {
            for slot in &mut src[pos..pos + count] {
                *slot = symbol;
            }
            pos += count;
        }
        let expected = [
            0x99, 0x99, 0x99, 0x39, 0x3A, 0xE8, 0xA0, 0x83, 0x0E, 0x3A, 0xE8, 0xA0, 0x83, 0x0E,
            0x3A, 0xE8, 0xF0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xBF, 0x56, 0xA3, 0x5C, 0xA4, 0x5D, 0xA4, 0x5D, 0xA4, 0x5D, 0xA4, 0x3B, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x01,
        ];
        let mut compressed = [0u8; 128];

        let c_size = compress_using_ctable(&mut compressed, &src, &ctable).unwrap();

        assert_eq!(c_size, expected.len());
        assert_eq!(&compressed[..c_size], &expected);

        let mut ncount = crate::decode::fse::NCount {
            normalized_counter: [0; crate::decode::fse::FSE_MAX_SYMBOL_VALUE + 1],
            max_symbol_value: 6,
            table_log: 5,
            bytes_read: 0,
        };
        ncount.normalized_counter[..7].copy_from_slice(&norm);
        let dtable = crate::decode::fse::build_dtable(&ncount).unwrap();
        let mut decoded = [0u8; 192];
        let decoded_size =
            crate::decode::fse::decompress_using_dtable(&mut decoded, &expected, &dtable).unwrap();
        assert_eq!(decoded_size, src.len());
        assert_eq!(&decoded[..decoded_size], &src);
    }
}
