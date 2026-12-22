use super::{
    ErrorCode, Result,
    bitstream::{BitDStream, BitDStreamStatus},
};
use crate::{endian::read_le32, hash::highbit32};

/// Smallest table log of the format.
pub(crate) const FSE_MIN_TABLELOG: u32 = 5;
/// Largest table log that a decoding table supports.
pub(crate) const FSE_MAX_TABLELOG: u32 = 12;
/// Largest table log that a header can declare.
pub(crate) const FSE_TABLELOG_ABSOLUTE_MAX: u32 = 15;
/// Largest symbol.
pub(crate) const FSE_MAX_SYMBOL_VALUE: usize = 255;
/// Number of entries in a decoding table.
pub(crate) const FSE_MAX_TABLESIZE: usize = 1 << FSE_MAX_TABLELOG;

/// Normalized counts of the symbols from a table header.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NCount {
    pub(crate) normalized_counter: [i16; FSE_MAX_SYMBOL_VALUE + 1],
    pub(crate) max_symbol_value: u32,
    pub(crate) table_log: u32,
    pub(crate) bytes_read: usize,
}

/// Entry of a decoding table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DecodeEntry {
    pub(crate) new_state: u16,
    pub(crate) symbol: u8,
    pub(crate) nb_bits: u8,
}

/// Decoding table of an FSE stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DecodeTable {
    pub(crate) table_log: u16,
    pub(crate) fast_mode: bool,
    pub(crate) entries: [DecodeEntry; FSE_MAX_TABLESIZE],
}

impl DecodeTable {
    /// Returns an empty table.
    pub(crate) const fn new() -> Self {
        Self {
            table_log: 0,
            fast_mode: false,
            entries: [DecodeEntry {
                new_state: 0,
                symbol: 0,
                nb_bits: 0,
            }; FSE_MAX_TABLESIZE],
        }
    }
}

/// State of an FSE decoder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DState {
    pub(crate) state: usize,
}

impl DState {
    /// Reads the first state.
    pub(crate) fn init(bit_d: &mut BitDStream<'_>, table: &DecodeTable) -> Result<Self> {
        let state = bit_d.read_bits(u32::from(table.table_log));
        bit_d.reload();
        if state >= (1usize << table.table_log) {
            return Err(ErrorCode::CorruptionDetected);
        }
        Ok(Self { state })
    }

    /// Returns the symbol of the state and reads the next state.
    pub(crate) fn decode_symbol(
        &mut self,
        bit_d: &mut BitDStream<'_>,
        table: &DecodeTable,
    ) -> Result<u8> {
        let d_info = *table
            .entries
            .get(self.state)
            .ok_or(ErrorCode::CorruptionDetected)?;
        let symbol = d_info.symbol;
        let low_bits = bit_d.read_bits(u32::from(d_info.nb_bits));
        self.state = usize::from(d_info.new_state) + low_bits;
        Ok(symbol)
    }

    /// Returns the symbol of the state and reads the next state from at least one bit.
    pub(crate) fn decode_symbol_fast(
        &mut self,
        bit_d: &mut BitDStream<'_>,
        table: &DecodeTable,
    ) -> Result<u8> {
        let d_info = *table
            .entries
            .get(self.state)
            .ok_or(ErrorCode::CorruptionDetected)?;
        let symbol = d_info.symbol;
        let low_bits = bit_d.read_bits_fast(u32::from(d_info.nb_bits));
        self.state = usize::from(d_info.new_state) + low_bits;
        Ok(symbol)
    }
}

/// Reads the normalized counts of the symbols up to `max_symbol_value`.
pub(crate) fn read_ncount(header: &[u8], max_symbol_value: u32) -> Result<NCount> {
    let mut normalized_counter = [0i16; FSE_MAX_SYMBOL_VALUE + 1];
    let mut max_sv = max_symbol_value;
    let mut table_log = 0;
    let bytes_read =
        read_ncount_body(&mut normalized_counter, &mut max_sv, &mut table_log, header)?;
    Ok(NCount {
        normalized_counter,
        max_symbol_value: max_sv,
        table_log,
        bytes_read,
    })
}

/// Builds the decoding table for normalized counts.
pub(crate) fn build_dtable(ncount: &NCount) -> Result<DecodeTable> {
    let table_log = ncount.table_log;
    let max_symbol_value = ncount.max_symbol_value;
    if max_symbol_value as usize > FSE_MAX_SYMBOL_VALUE {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }
    if table_log > FSE_MAX_TABLELOG {
        return Err(ErrorCode::TableLogTooLarge);
    }

    let max_sv1 = max_symbol_value as usize + 1;
    let table_size = 1usize << table_log;
    let mut high_threshold = table_size - 1;
    let mut symbol_next = [0u16; FSE_MAX_SYMBOL_VALUE + 1];
    let mut table = DecodeTable::new();
    table.table_log = table_log as u16;
    table.fast_mode = true;

    let large_limit = 1i16 << (table_log - 1);
    for (symbol, next) in symbol_next.iter_mut().enumerate().take(max_sv1) {
        let normalized = ncount.normalized_counter[symbol];
        if normalized == -1 {
            table.entries[high_threshold].symbol = symbol as u8;
            high_threshold = high_threshold.saturating_sub(1);
            *next = 1;
        } else {
            if normalized >= large_limit {
                table.fast_mode = false;
            }
            *next = normalized as u16;
        }
    }

    let table_mask = table_size - 1;
    let step = table_step(table_size);
    let mut position = 0usize;
    for (symbol, &normalized) in ncount.normalized_counter[..max_sv1].iter().enumerate() {
        for _ in 0..normalized {
            table.entries[position].symbol = symbol as u8;
            position = (position + step) & table_mask;
            while position > high_threshold {
                position = (position + step) & table_mask;
            }
        }
    }
    if position != 0 {
        return Err(ErrorCode::Generic);
    }

    for entry in &mut table.entries[..table_size] {
        let symbol = entry.symbol as usize;
        let next_state = symbol_next[symbol];
        symbol_next[symbol] = symbol_next[symbol].wrapping_add(1);
        let nb_bits = table_log - highbit32(u32::from(next_state));
        entry.nb_bits = nb_bits as u8;
        entry.new_state = ((u32::from(next_state) << nb_bits) - table_size as u32) as u16;
    }

    Ok(table)
}

/// Decompresses `src`, which starts with a table header, and returns the number of symbols.
pub(crate) fn decompress(dst: &mut [u8], src: &[u8], max_log: u32) -> Result<usize> {
    let ncount = read_ncount(src, FSE_MAX_SYMBOL_VALUE as u32)?;
    if ncount.table_log > max_log {
        return Err(ErrorCode::TableLogTooLarge);
    }
    let dtable = build_dtable(&ncount)?;
    decompress_using_dtable(dst, &src[ncount.bytes_read..], &dtable)
}

/// Decompresses `src` with `table` and returns the number of symbols.
pub(crate) fn decompress_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DecodeTable,
) -> Result<usize> {
    decompress_using_dtable_generic(dst, src, table, table.fast_mode)
}

/// Decompresses two interleaved states. `fast` tells that no state update reads zero bits.
fn decompress_using_dtable_generic(
    dst: &mut [u8],
    src: &[u8],
    table: &DecodeTable,
    fast: bool,
) -> Result<usize> {
    let mut op = 0usize;
    let omax = dst.len();
    let olimit = omax.saturating_sub(3);

    let mut bit_d = BitDStream::new(src)?;
    let mut state1 = DState::init(&mut bit_d, table)?;
    let mut state2 = DState::init(&mut bit_d, table)?;

    if bit_d.reload() == BitDStreamStatus::Overflow {
        return Err(ErrorCode::CorruptionDetected);
    }

    while bit_d.reload() == BitDStreamStatus::Unfinished && op < olimit {
        dst[op] = get_symbol(&mut state1, &mut bit_d, table, fast)?;
        op += 1;

        if FSE_MAX_TABLELOG * 2 + 7 > usize::BITS {
            bit_d.reload();
        }

        dst[op] = get_symbol(&mut state2, &mut bit_d, table, fast)?;
        op += 1;

        if FSE_MAX_TABLELOG * 4 + 7 > usize::BITS && bit_d.reload() > BitDStreamStatus::Unfinished {
            break;
        }

        dst[op] = get_symbol(&mut state1, &mut bit_d, table, fast)?;
        op += 1;

        if FSE_MAX_TABLELOG * 2 + 7 > usize::BITS {
            bit_d.reload();
        }

        dst[op] = get_symbol(&mut state2, &mut bit_d, table, fast)?;
        op += 1;
    }

    loop {
        if omax.saturating_sub(op) < 2 {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        dst[op] = get_symbol(&mut state1, &mut bit_d, table, fast)?;
        op += 1;
        if bit_d.reload() == BitDStreamStatus::Overflow {
            dst[op] = get_symbol(&mut state2, &mut bit_d, table, fast)?;
            op += 1;
            break;
        }

        if omax.saturating_sub(op) < 2 {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        dst[op] = get_symbol(&mut state2, &mut bit_d, table, fast)?;
        op += 1;
        if bit_d.reload() == BitDStreamStatus::Overflow {
            dst[op] = get_symbol(&mut state1, &mut bit_d, table, fast)?;
            op += 1;
            break;
        }
    }

    Ok(op)
}

/// Returns the next symbol of `state`.
fn get_symbol(
    state: &mut DState,
    bit_d: &mut BitDStream<'_>,
    table: &DecodeTable,
    fast: bool,
) -> Result<u8> {
    if fast {
        state.decode_symbol_fast(bit_d, table)
    } else {
        state.decode_symbol(bit_d, table)
    }
}

/// Reads the normalized counts and returns the size of the header.
fn read_ncount_body(
    normalized_counter: &mut [i16; FSE_MAX_SYMBOL_VALUE + 1],
    max_symbol_value: &mut u32,
    table_log: &mut u32,
    header: &[u8],
) -> Result<usize> {
    if header.len() < 8 {
        let mut buffer = [0u8; 8];
        buffer[..header.len()].copy_from_slice(header);
        let count_size =
            read_ncount_body(normalized_counter, max_symbol_value, table_log, &buffer)?;
        if count_size > header.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        return Ok(count_size);
    }

    let max_sv1 = max_symbol_value
        .checked_add(1)
        .ok_or(ErrorCode::MaxSymbolValueTooLarge)?;
    if max_sv1 as usize > normalized_counter.len() {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }
    normalized_counter[..max_sv1 as usize].fill(0);

    let mut ip = 0usize;
    let mut bit_stream = read_le32(&header[ip..])?;
    let mut nb_bits = (bit_stream & 0x0F) as i32 + FSE_MIN_TABLELOG as i32;
    if nb_bits > FSE_TABLELOG_ABSOLUTE_MAX as i32 {
        return Err(ErrorCode::TableLogTooLarge);
    }
    bit_stream >>= 4;
    let mut bit_count = 4i32;
    *table_log = nb_bits as u32;

    let mut remaining = (1i32 << nb_bits) + 1;
    let mut threshold = 1i32 << nb_bits;
    nb_bits += 1;

    let mut charnum = 0u32;
    let mut previous0 = false;

    loop {
        if previous0 {
            let mut repeats = ((!bit_stream) | 0x8000_0000).trailing_zeros() >> 1;
            while repeats >= 12 {
                charnum += 36;
                if ip <= header.len() - 7 {
                    ip += 3;
                } else {
                    bit_count -= 8 * ((header.len() - 7) as i32 - ip as i32);
                    bit_count &= 31;
                    ip = header.len() - 4;
                }
                bit_stream = read_le32(&header[ip..])? >> bit_count;
                repeats = ((!bit_stream) | 0x8000_0000).trailing_zeros() >> 1;
            }
            charnum += 3 * repeats;
            bit_stream >>= 2 * repeats;
            bit_count += 2 * repeats as i32;

            charnum += bit_stream & 3;
            bit_count += 2;
            if charnum >= max_sv1 {
                break;
            }

            if ip <= header.len() - 7 || ip + ((bit_count >> 3) as usize) <= header.len() - 4 {
                ip += (bit_count >> 3) as usize;
                bit_count &= 7;
            } else {
                bit_count -= 8 * ((header.len() - 4) as i32 - ip as i32);
                bit_count &= 31;
                ip = header.len() - 4;
            }
            bit_stream = read_le32(&header[ip..])? >> bit_count;
        }

        let max = (2 * threshold - 1) - remaining;
        let count;
        if (bit_stream & ((threshold - 1) as u32)) < max as u32 {
            count = (bit_stream & ((threshold - 1) as u32)) as i32;
            bit_count += nb_bits - 1;
        } else {
            let mut next = (bit_stream & ((2 * threshold - 1) as u32)) as i32;
            if next >= threshold {
                next -= max;
            }
            count = next;
            bit_count += nb_bits;
        }

        let count = count - 1;
        if count >= 0 {
            remaining -= count;
        } else {
            remaining += count;
        }
        if charnum as usize >= normalized_counter.len() {
            break;
        }
        normalized_counter[charnum as usize] = count as i16;
        charnum += 1;
        previous0 = count == 0;

        if remaining < threshold {
            if remaining <= 1 {
                break;
            }
            nb_bits = highbit32(remaining as u32) as i32 + 1;
            threshold = 1 << (nb_bits - 1);
        }
        if charnum >= max_sv1 {
            break;
        }

        if ip <= header.len() - 7 || ip + ((bit_count >> 3) as usize) <= header.len() - 4 {
            ip += (bit_count >> 3) as usize;
            bit_count &= 7;
        } else {
            bit_count -= 8 * ((header.len() - 4) as i32 - ip as i32);
            bit_count &= 31;
            ip = header.len() - 4;
        }
        bit_stream = read_le32(&header[ip..])? >> bit_count;
    }

    if remaining != 1 {
        return Err(ErrorCode::CorruptionDetected);
    }
    if charnum > max_sv1 {
        return Err(ErrorCode::MaxSymbolValueTooSmall);
    }
    if bit_count > 32 {
        return Err(ErrorCode::CorruptionDetected);
    }
    *max_symbol_value = charnum - 1;
    ip += ((bit_count + 7) >> 3) as usize;
    Ok(ip)
}

/// Returns the distance of successive symbols in a table.
fn table_step(table_size: usize) -> usize {
    (table_size >> 1) + (table_size >> 3) + 3
}
