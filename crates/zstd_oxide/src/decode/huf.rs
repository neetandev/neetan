use core::cmp::min;

use super::{
    ErrorCode, Result,
    bitstream::{BitDStream, BitDStreamStatus},
    fse,
};
use crate::{
    endian::{load_le64, read_le16},
    hash::highbit32,
};

/// Largest table log.
pub(crate) const HUF_TABLELOG_MAX: usize = 12;
/// Largest symbol.
pub(crate) const HUF_SYMBOLVALUE_MAX: usize = 255;
/// Largest table log that a header can declare.
pub(crate) const HUF_TABLELOG_ABSOLUTEMAX: usize = 12;
/// Table log that the fast loops support.
pub(crate) const HUF_DECODER_FAST_TABLELOG: usize = 11;
/// Number of entries for the largest table log.
pub(crate) const HUF_DTABLE_MAX_TABLESIZE: usize = 1 << HUF_TABLELOG_MAX;
/// Number of entries of a single symbol table.
pub(crate) const HUF_X1_MAX_TABLESIZE: usize = HUF_DTABLE_MAX_TABLESIZE;
/// Number of entries of a double symbol table.
pub(crate) const HUF_X2_MAX_TABLESIZE: usize = HUF_DTABLE_MAX_TABLESIZE;

/// Weights of the symbols from a table header.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReadStats {
    pub(crate) huff_weight: [u8; HUF_SYMBOLVALUE_MAX + 1],
    pub(crate) rank_stats: [u32; HUF_TABLELOG_MAX + 1],
    pub(crate) nb_symbols: u32,
    pub(crate) table_log: u32,
    pub(crate) bytes_read: usize,
}

/// Entry of a table that decodes one symbol.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeltX1 {
    pub(crate) nb_bits: u8,
    pub(crate) byte: u8,
}

/// Table that decodes one symbol for each lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DTableX1 {
    pub(crate) max_table_log: u8,
    pub(crate) table_log: u8,
    pub(crate) entries: [DeltX1; HUF_X1_MAX_TABLESIZE],
}

impl DTableX1 {
    /// Returns an empty table.
    pub(crate) const fn new() -> Self {
        Self {
            max_table_log: (HUF_TABLELOG_MAX - 1) as u8,
            table_log: 0,
            entries: [DeltX1 {
                nb_bits: 0,
                byte: 0,
            }; HUF_X1_MAX_TABLESIZE],
        }
    }
}

/// Entry of a table that decodes up to two symbols.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeltX2 {
    pub(crate) sequence: u16,
    pub(crate) nb_bits: u8,
    pub(crate) length: u8,
}

/// Table that decodes up to two symbols for each lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DTableX2 {
    pub(crate) max_table_log: u8,
    pub(crate) table_log: u8,
    pub(crate) entries: [DeltX2; HUF_X2_MAX_TABLESIZE],
}

impl DTableX2 {
    /// Returns an empty table.
    pub(crate) const fn new() -> Self {
        Self {
            max_table_log: HUF_TABLELOG_MAX as u8,
            table_log: 0,
            entries: [DeltX2 {
                sequence: 0,
                nb_bits: 0,
                length: 0,
            }; HUF_X2_MAX_TABLESIZE],
        }
    }
}

/// Kind of a decoding table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DTableType {
    X1,
    X2,
}

/// Decoding table of a literals section.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DTable {
    X1(DTableX1),
    X2(DTableX2),
}

impl DTable {
    /// Returns an empty table.
    pub(crate) const fn new() -> Self {
        Self::X1(DTableX1::new())
    }
}

/// Reads the weights of the symbols.
pub(crate) fn read_stats(src: &[u8]) -> Result<ReadStats> {
    let mut huff_weight = [0u8; HUF_SYMBOLVALUE_MAX + 1];
    let mut rank_stats = [0u32; HUF_TABLELOG_MAX + 1];
    let (bytes_read, nb_symbols, table_log) =
        read_stats_into(&mut huff_weight, &mut rank_stats, src)?;
    Ok(ReadStats {
        huff_weight,
        rank_stats,
        nb_symbols,
        table_log,
        bytes_read,
    })
}

/// Reads the weights and returns the header size, the number of symbols and the table log.
pub(crate) fn read_stats_into(
    huff_weight: &mut [u8],
    rank_stats: &mut [u32; HUF_TABLELOG_MAX + 1],
    src: &[u8],
) -> Result<(usize, u32, u32)> {
    if src.is_empty() {
        return Err(ErrorCode::SrcSizeWrong);
    }
    if huff_weight.is_empty() {
        return Err(ErrorCode::CorruptionDetected);
    }

    let mut i_size = usize::from(src[0]);
    let o_size;

    if i_size >= 128 {
        o_size = i_size - 127;
        i_size = o_size.div_ceil(2);
        if i_size + 1 > src.len() {
            return Err(ErrorCode::SrcSizeWrong);
        }
        if o_size >= huff_weight.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        let ip = &src[1..];
        let mut n = 0usize;
        while n < o_size {
            huff_weight[n] = ip[n / 2] >> 4;
            huff_weight[n + 1] = ip[n / 2] & 15;
            n += 2;
        }
    } else {
        if i_size + 1 > src.len() {
            return Err(ErrorCode::SrcSizeWrong);
        }
        if huff_weight.len() < 2 {
            return Err(ErrorCode::CorruptionDetected);
        }
        let hw_limit = huff_weight.len() - 1;
        o_size = fse::decompress(&mut huff_weight[..hw_limit], &src[1..1 + i_size], 6)?;
    }

    rank_stats.fill(0);
    let mut weight_total = 0u32;
    for &weight in &huff_weight[..o_size] {
        if usize::from(weight) > HUF_TABLELOG_MAX {
            return Err(ErrorCode::CorruptionDetected);
        }
        rank_stats[usize::from(weight)] += 1;
        weight_total += (1u32 << weight) >> 1;
    }
    if weight_total == 0 {
        return Err(ErrorCode::CorruptionDetected);
    }

    let table_log = highbit32(weight_total) + 1;
    if table_log as usize > HUF_TABLELOG_MAX {
        return Err(ErrorCode::CorruptionDetected);
    }

    let total = 1u32 << table_log;
    let rest = total
        .checked_sub(weight_total)
        .ok_or(ErrorCode::CorruptionDetected)?;
    if rest == 0 {
        return Err(ErrorCode::CorruptionDetected);
    }
    let rest_highbit = highbit32(rest);
    let verif = 1u32 << rest_highbit;
    let last_weight = rest_highbit + 1;
    if verif != rest {
        return Err(ErrorCode::CorruptionDetected);
    }
    if last_weight as usize > HUF_TABLELOG_MAX || o_size >= huff_weight.len() {
        return Err(ErrorCode::CorruptionDetected);
    }
    huff_weight[o_size] = last_weight as u8;
    rank_stats[last_weight as usize] += 1;

    if rank_stats[1] < 2 || (rank_stats[1] & 1) != 0 {
        return Err(ErrorCode::CorruptionDetected);
    }

    Ok((i_size + 1, (o_size + 1) as u32, table_log))
}

/// Reads a table header into a single symbol table and returns the header size.
pub(crate) fn read_dtable_x1_into(table: &mut DTableX1, src: &[u8]) -> Result<usize> {
    let mut stats = read_stats(src)?;
    let max_table_log = u32::from(table.max_table_log) + 1;
    let target_table_log = core::cmp::min(max_table_log, HUF_DECODER_FAST_TABLELOG as u32);
    let table_log = rescale_stats(
        &mut stats.huff_weight,
        &mut stats.rank_stats,
        stats.nb_symbols,
        stats.table_log,
        target_table_log,
    );
    if table_log > max_table_log {
        return Err(ErrorCode::TableLogTooLarge);
    }
    table.table_log = table_log as u8;

    let mut symbols = [0u8; HUF_SYMBOLVALUE_MAX + 1];
    let mut rank_start = [0u32; HUF_TABLELOG_ABSOLUTEMAX + 1];
    let mut next_rank_start = 0u32;
    for (n, start) in rank_start
        .iter_mut()
        .enumerate()
        .take(table_log as usize + 1)
    {
        let curr = next_rank_start;
        next_rank_start += stats.rank_stats[n];
        *start = curr;
    }
    let weights = &stats.huff_weight[..stats.nb_symbols as usize];
    for (n, &weight) in weights.iter().enumerate() {
        let weight = usize::from(weight);
        let pos = rank_start[weight] as usize;
        if pos >= symbols.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        symbols[pos] = n as u8;
        rank_start[weight] += 1;
    }

    let mut symbol = stats.rank_stats[0] as usize;
    let mut rank_start_acc = 0usize;
    let rank_stats = &stats.rank_stats[..=table_log as usize];
    for (weight, &symbol_count) in rank_stats.iter().enumerate().skip(1) {
        let symbol_count = symbol_count as usize;
        let length = (1usize << weight) >> 1;
        let mut u_start = rank_start_acc;
        let nb_bits = (table_log as usize + 1 - weight) as u8;

        for s in 0..symbol_count {
            let entry = DeltX1 {
                nb_bits,
                byte: symbols[symbol + s],
            };
            let end = u_start
                .checked_add(length)
                .ok_or(ErrorCode::CorruptionDetected)?;
            if end > table.entries.len() {
                return Err(ErrorCode::CorruptionDetected);
            }
            table.entries[u_start..end].fill(entry);
            u_start = end;
        }
        symbol += symbol_count;
        rank_start_acc = rank_start_acc
            .checked_add(
                symbol_count
                    .checked_mul(length)
                    .ok_or(ErrorCode::CorruptionDetected)?,
            )
            .ok_or(ErrorCode::CorruptionDetected)?;
    }

    Ok(stats.bytes_read)
}

/// Reads a table header into a double symbol table and returns the header size.
pub(crate) fn read_dtable_x2_into(table: &mut DTableX2, src: &[u8]) -> Result<usize> {
    let stats = read_stats(src)?;
    let table_log = stats.table_log;
    let mut max_table_log = u32::from(table.max_table_log);
    if max_table_log > HUF_TABLELOG_MAX as u32 {
        return Err(ErrorCode::TableLogTooLarge);
    }
    if table_log > max_table_log {
        return Err(ErrorCode::TableLogTooLarge);
    }
    if table_log <= HUF_DECODER_FAST_TABLELOG as u32
        && max_table_log > HUF_DECODER_FAST_TABLELOG as u32
    {
        max_table_log = HUF_DECODER_FAST_TABLELOG as u32;
    }

    let mut max_weight = table_log as usize;
    while max_weight > 0 && stats.rank_stats[max_weight] == 0 {
        max_weight -= 1;
    }
    if max_weight == 0 {
        return Err(ErrorCode::CorruptionDetected);
    }

    let mut rank_start = [0u32; HUF_TABLELOG_MAX + 2];
    let mut next_rank_start = 0u32;
    for (weight, start) in rank_start
        .iter_mut()
        .enumerate()
        .take(max_weight + 1)
        .skip(1)
    {
        let curr = next_rank_start;
        next_rank_start = next_rank_start
            .checked_add(stats.rank_stats[weight])
            .ok_or(ErrorCode::CorruptionDetected)?;
        *start = curr;
    }
    rank_start[max_weight + 1] = next_rank_start;

    let mut sorted_symbols = [0u8; HUF_SYMBOLVALUE_MAX + 1];
    let mut rank_next = rank_start;
    let weights = &stats.huff_weight[..stats.nb_symbols as usize];
    for (symbol, &weight) in weights.iter().enumerate() {
        let weight = usize::from(weight);
        if weight == 0 {
            continue;
        }
        if weight > max_weight {
            return Err(ErrorCode::CorruptionDetected);
        }
        let rank = rank_next[weight] as usize;
        if rank >= sorted_symbols.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        sorted_symbols[rank] = symbol as u8;
        rank_next[weight] = rank_next[weight]
            .checked_add(1)
            .ok_or(ErrorCode::CorruptionDetected)?;
    }

    let mut rank_val = [[0u32; HUF_TABLELOG_MAX + 1]; HUF_TABLELOG_MAX];
    let rescale = max_table_log as i32 - table_log as i32 - 1;
    let mut next_rank_val = 0u32;
    for (weight, value) in rank_val[0]
        .iter_mut()
        .enumerate()
        .take(max_weight + 1)
        .skip(1)
    {
        let curr = next_rank_val;
        let shift = (weight as i32 + rescale) as u32;
        next_rank_val = next_rank_val
            .checked_add(
                stats.rank_stats[weight]
                    .checked_shl(shift)
                    .ok_or(ErrorCode::CorruptionDetected)?,
            )
            .ok_or(ErrorCode::CorruptionDetected)?;
        *value = curr;
    }

    let rank_val0 = rank_val[0];
    let min_bits = table_log + 1 - max_weight as u32;
    let consumed_end = max_table_log
        .checked_sub(min_bits)
        .and_then(|value| value.checked_add(1))
        .ok_or(ErrorCode::CorruptionDetected)?;
    for consumed in min_bits..consumed_end {
        let consumed = consumed as usize;
        if consumed >= rank_val.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        for (weight, value) in rank_val[consumed]
            .iter_mut()
            .enumerate()
            .take(max_weight + 1)
            .skip(1)
        {
            *value = rank_val0[weight] >> consumed;
        }
    }

    table.table_log = max_table_log as u8;
    fill_dtable_x2(
        &mut table.entries,
        max_table_log,
        &sorted_symbols,
        &rank_start,
        &rank_val,
        max_weight,
        table_log + 1,
    )?;

    Ok(stats.bytes_read)
}

/// Reads a table header into the kind of table that suits the sizes.
pub(crate) fn read_dtable_into(
    table: &mut DTable,
    src: &[u8],
    dst_size: usize,
    c_src_size: usize,
) -> Result<usize> {
    match select_decoder(dst_size, c_src_size) {
        DTableType::X1 => {
            if !matches!(table, DTable::X1(_)) {
                *table = DTable::X1(DTableX1::new());
            }
            match table {
                DTable::X1(table) => read_dtable_x1_into(table, src),
                DTable::X2(_) => unreachable!(),
            }
        }
        DTableType::X2 => {
            if !matches!(table, DTable::X2(_)) {
                *table = DTable::X2(DTableX2::new());
            }
            match table {
                DTable::X1(_) => unreachable!(),
                DTable::X2(table) => read_dtable_x2_into(table, src),
            }
        }
    }
}

/// Selects the kind of table with the shorter estimated decoding time.
pub(crate) fn select_decoder(dst_size: usize, c_src_size: usize) -> DTableType {
    /// Table time and time for 256 bytes of both kinds, by the compression ratio.
    const ALGO_TIME: [[(u32, u32); 2]; 16] = [
        [(0, 0), (1, 1)],
        [(0, 0), (1, 1)],
        [(150, 216), (381, 119)],
        [(170, 205), (514, 112)],
        [(177, 199), (539, 110)],
        [(197, 194), (644, 107)],
        [(221, 192), (735, 107)],
        [(256, 189), (881, 106)],
        [(359, 188), (1167, 109)],
        [(582, 187), (1570, 114)],
        [(688, 187), (1712, 122)],
        [(825, 186), (1965, 136)],
        [(976, 185), (2131, 150)],
        [(1180, 186), (2070, 175)],
        [(1377, 185), (1731, 202)],
        [(1412, 185), (1695, 202)],
    ];

    if dst_size == 0 {
        return DTableType::X1;
    }
    let q = if c_src_size >= dst_size {
        15
    } else {
        c_src_size * 16 / dst_size
    };
    let d256 = (dst_size >> 8) as u32;
    let d_time0 = ALGO_TIME[q][0].0 + ALGO_TIME[q][0].1 * d256;
    let mut d_time1 = ALGO_TIME[q][1].0 + ALGO_TIME[q][1].1 * d256;
    d_time1 += d_time1 >> 5;
    if d_time1 < d_time0 {
        DTableType::X2
    } else {
        DTableType::X1
    }
}

/// Decodes one symbol.
pub(crate) fn decode_symbol_x1(bit_d: &mut BitDStream<'_>, table: &DTableX1) -> Result<u8> {
    let value = bit_d.look_bits_fast(u32::from(table.table_log));
    let entry = table
        .entries
        .get(value)
        .ok_or(ErrorCode::CorruptionDetected)?;
    bit_d.skip_bits(u32::from(entry.nb_bits));
    Ok(entry.byte)
}

/// Decodes one symbol to `dst` at `op`.
#[inline(always)]
fn decode_symbol_x1_fast(
    dst: &mut [u8],
    op: &mut usize,
    bit_d: &mut BitDStream<'_>,
    table: &DTableX1,
) {
    let value = bit_d.look_bits_fast(u32::from(table.table_log));
    let entry = table.entries[value];
    dst[*op] = entry.byte;
    *op += 1;
    bit_d.skip_bits(u32::from(entry.nb_bits));
}

/// Decompresses a single stream with a single symbol table.
pub(crate) fn decompress1x1_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DTableX1,
) -> Result<usize> {
    let mut bit_d = BitDStream::new(src)?;
    decode_stream_x1(dst, &mut bit_d, table)?;
    if !bit_d.end_of_dstream() {
        return Err(ErrorCode::CorruptionDetected);
    }
    Ok(dst.len())
}

/// Decompresses four streams with a single symbol table.
pub(crate) fn decompress4x1_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DTableX1,
) -> Result<usize> {
    if src.len() < 10 || dst.len() < 6 {
        return Err(ErrorCode::CorruptionDetected);
    }
    match decompress4x1_fast(dst, src, table)? {
        Some(decoded) => Ok(decoded),
        None => decompress4x1_general(dst, src, table),
    }
}

/// Decompresses four streams of any size with a single symbol table.
///
/// `src` has at least 10 bytes and `dst` at least 6 bytes.
fn decompress4x1_general(dst: &mut [u8], src: &[u8], table: &DTableX1) -> Result<usize> {
    let length1 = usize::from(read_le16(src)?);
    let length2 = usize::from(read_le16(&src[2..])?);
    let length3 = usize::from(read_le16(&src[4..])?);
    let stream4_start = 6usize
        .checked_add(length1)
        .and_then(|v| v.checked_add(length2))
        .and_then(|v| v.checked_add(length3))
        .ok_or(ErrorCode::CorruptionDetected)?;
    if stream4_start > src.len() {
        return Err(ErrorCode::CorruptionDetected);
    }

    let segment_size = dst.len().div_ceil(4);
    let start2 = segment_size;
    let start3 = start2 + segment_size;
    let start4 = start3 + segment_size;
    if start4 > dst.len() {
        return Err(ErrorCode::CorruptionDetected);
    }

    let stream1 = &src[6..6 + length1];
    let stream2 = &src[6 + length1..6 + length1 + length2];
    let stream3 = &src[6 + length1 + length2..stream4_start];
    let stream4 = &src[stream4_start..];

    let (seg1, rest) = dst.split_at_mut(start2);
    let (seg2, rest) = rest.split_at_mut(segment_size);
    let (seg3, seg4) = rest.split_at_mut(segment_size);

    let mut bit_d1 = BitDStream::new(stream1)?;
    let mut bit_d2 = BitDStream::new(stream2)?;
    let mut bit_d3 = BitDStream::new(stream3)?;
    let mut bit_d4 = BitDStream::new(stream4)?;
    let mut op1 = 0usize;
    let mut op2 = 0usize;
    let mut op3 = 0usize;
    let mut op4 = 0usize;
    let mut end_signal = true;

    while end_signal
        && seg1.len().saturating_sub(op1) >= size_of::<usize>()
        && seg2.len().saturating_sub(op2) >= size_of::<usize>()
        && seg3.len().saturating_sub(op3) >= size_of::<usize>()
        && seg4.len().saturating_sub(op4) >= size_of::<usize>()
    {
        if usize::BITS == 64 {
            decode_symbol_x1_fast(seg1, &mut op1, &mut bit_d1, table);
            decode_symbol_x1_fast(seg2, &mut op2, &mut bit_d2, table);
            decode_symbol_x1_fast(seg3, &mut op3, &mut bit_d3, table);
            decode_symbol_x1_fast(seg4, &mut op4, &mut bit_d4, table);
        }
        decode_symbol_x1_fast(seg1, &mut op1, &mut bit_d1, table);
        decode_symbol_x1_fast(seg2, &mut op2, &mut bit_d2, table);
        decode_symbol_x1_fast(seg3, &mut op3, &mut bit_d3, table);
        decode_symbol_x1_fast(seg4, &mut op4, &mut bit_d4, table);
        if usize::BITS == 64 {
            decode_symbol_x1_fast(seg1, &mut op1, &mut bit_d1, table);
            decode_symbol_x1_fast(seg2, &mut op2, &mut bit_d2, table);
            decode_symbol_x1_fast(seg3, &mut op3, &mut bit_d3, table);
            decode_symbol_x1_fast(seg4, &mut op4, &mut bit_d4, table);
        }
        decode_symbol_x1_fast(seg1, &mut op1, &mut bit_d1, table);
        decode_symbol_x1_fast(seg2, &mut op2, &mut bit_d2, table);
        decode_symbol_x1_fast(seg3, &mut op3, &mut bit_d3, table);
        decode_symbol_x1_fast(seg4, &mut op4, &mut bit_d4, table);
        end_signal = bit_d1.reload_fast() == BitDStreamStatus::Unfinished
            && bit_d2.reload_fast() == BitDStreamStatus::Unfinished
            && bit_d3.reload_fast() == BitDStreamStatus::Unfinished
            && bit_d4.reload_fast() == BitDStreamStatus::Unfinished;
    }

    if op1 > seg1.len() || op2 > seg2.len() || op3 > seg3.len() || op4 > seg4.len() {
        return Err(ErrorCode::CorruptionDetected);
    }
    decode_stream_x1(&mut seg1[op1..], &mut bit_d1, table)?;
    decode_stream_x1(&mut seg2[op2..], &mut bit_d2, table)?;
    decode_stream_x1(&mut seg3[op3..], &mut bit_d3, table)?;
    decode_stream_x1(&mut seg4[op4..], &mut bit_d4, table)?;

    if !bit_d1.end_of_dstream()
        || !bit_d2.end_of_dstream()
        || !bit_d3.end_of_dstream()
        || !bit_d4.end_of_dstream()
    {
        return Err(ErrorCode::CorruptionDetected);
    }

    Ok(dst.len())
}

/// Decompresses a single stream with a double symbol table.
pub(crate) fn decompress1x2_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DTableX2,
) -> Result<usize> {
    let mut bit_d = BitDStream::new(src)?;
    decode_stream_x2(dst, &mut bit_d, table)?;
    if !bit_d.end_of_dstream() {
        return Err(ErrorCode::CorruptionDetected);
    }
    Ok(dst.len())
}

/// Decompresses four streams with a double symbol table.
pub(crate) fn decompress4x2_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DTableX2,
) -> Result<usize> {
    if src.len() < 10 || dst.len() < 6 {
        return Err(ErrorCode::CorruptionDetected);
    }
    match decompress4x2_fast(dst, src, table)? {
        Some(decoded) => Ok(decoded),
        None => decompress4x2_general(dst, src, table),
    }
}

/// Decompresses four streams of any size with a double symbol table.
///
/// `src` has at least 10 bytes and `dst` at least 6 bytes.
fn decompress4x2_general(dst: &mut [u8], src: &[u8], table: &DTableX2) -> Result<usize> {
    let length1 = usize::from(read_le16(src)?);
    let length2 = usize::from(read_le16(&src[2..])?);
    let length3 = usize::from(read_le16(&src[4..])?);
    let stream4_start = 6usize
        .checked_add(length1)
        .and_then(|v| v.checked_add(length2))
        .and_then(|v| v.checked_add(length3))
        .ok_or(ErrorCode::CorruptionDetected)?;
    if stream4_start > src.len() {
        return Err(ErrorCode::CorruptionDetected);
    }

    let segment_size = dst.len().div_ceil(4);
    let start2 = segment_size;
    let start3 = start2 + segment_size;
    let start4 = start3 + segment_size;
    if start4 > dst.len() {
        return Err(ErrorCode::CorruptionDetected);
    }

    let stream1 = &src[6..6 + length1];
    let stream2 = &src[6 + length1..6 + length1 + length2];
    let stream3 = &src[6 + length1 + length2..stream4_start];
    let stream4 = &src[stream4_start..];

    let (seg1, rest) = dst.split_at_mut(start2);
    let (seg2, rest) = rest.split_at_mut(segment_size);
    let (seg3, seg4) = rest.split_at_mut(segment_size);

    let mut bit_d1 = BitDStream::new(stream1)?;
    let mut bit_d2 = BitDStream::new(stream2)?;
    let mut bit_d3 = BitDStream::new(stream3)?;
    let mut bit_d4 = BitDStream::new(stream4)?;
    let mut op1 = 0usize;
    let mut op2 = 0usize;
    let mut op3 = 0usize;
    let mut op4 = 0usize;
    let mut end_signal = true;

    while end_signal
        && seg1.len().saturating_sub(op1) >= size_of::<usize>()
        && seg2.len().saturating_sub(op2) >= size_of::<usize>()
        && seg3.len().saturating_sub(op3) >= size_of::<usize>()
        && seg4.len().saturating_sub(op4) >= size_of::<usize>()
    {
        if usize::BITS == 64 {
            decode_symbol_x2_fast(seg1, &mut op1, &mut bit_d1, table);
            decode_symbol_x2_fast(seg2, &mut op2, &mut bit_d2, table);
            decode_symbol_x2_fast(seg3, &mut op3, &mut bit_d3, table);
            decode_symbol_x2_fast(seg4, &mut op4, &mut bit_d4, table);
        }
        decode_symbol_x2_fast(seg1, &mut op1, &mut bit_d1, table);
        decode_symbol_x2_fast(seg2, &mut op2, &mut bit_d2, table);
        decode_symbol_x2_fast(seg3, &mut op3, &mut bit_d3, table);
        decode_symbol_x2_fast(seg4, &mut op4, &mut bit_d4, table);
        if usize::BITS == 64 {
            decode_symbol_x2_fast(seg1, &mut op1, &mut bit_d1, table);
            decode_symbol_x2_fast(seg2, &mut op2, &mut bit_d2, table);
            decode_symbol_x2_fast(seg3, &mut op3, &mut bit_d3, table);
            decode_symbol_x2_fast(seg4, &mut op4, &mut bit_d4, table);
        }
        decode_symbol_x2_fast(seg1, &mut op1, &mut bit_d1, table);
        decode_symbol_x2_fast(seg2, &mut op2, &mut bit_d2, table);
        decode_symbol_x2_fast(seg3, &mut op3, &mut bit_d3, table);
        decode_symbol_x2_fast(seg4, &mut op4, &mut bit_d4, table);
        end_signal = bit_d1.reload_fast() == BitDStreamStatus::Unfinished
            && bit_d2.reload_fast() == BitDStreamStatus::Unfinished
            && bit_d3.reload_fast() == BitDStreamStatus::Unfinished
            && bit_d4.reload_fast() == BitDStreamStatus::Unfinished;
    }

    if op1 > seg1.len() || op2 > seg2.len() || op3 > seg3.len() || op4 > seg4.len() {
        return Err(ErrorCode::CorruptionDetected);
    }
    decode_stream_x2(&mut seg1[op1..], &mut bit_d1, table)?;
    decode_stream_x2(&mut seg2[op2..], &mut bit_d2, table)?;
    decode_stream_x2(&mut seg3[op3..], &mut bit_d3, table)?;
    decode_stream_x2(&mut seg4[op4..], &mut bit_d4, table)?;

    if !bit_d1.end_of_dstream()
        || !bit_d2.end_of_dstream()
        || !bit_d3.end_of_dstream()
        || !bit_d4.end_of_dstream()
    {
        return Err(ErrorCode::CorruptionDetected);
    }

    Ok(dst.len())
}

/// Decompresses a single stream.
pub(crate) fn decompress1x_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DTable,
) -> Result<usize> {
    match table {
        DTable::X1(table) => decompress1x1_using_dtable(dst, src, table),
        DTable::X2(table) => decompress1x2_using_dtable(dst, src, table),
    }
}

/// Decompresses four streams.
pub(crate) fn decompress4x_using_dtable(
    dst: &mut [u8],
    src: &[u8],
    table: &DTable,
) -> Result<usize> {
    match table {
        DTable::X1(table) => decompress4x1_using_dtable(dst, src, table),
        DTable::X2(table) => decompress4x2_using_dtable(dst, src, table),
    }
}

/// Raises the weights of a table to `target_table_log` and returns the new table log.
fn rescale_stats(
    huff_weight: &mut [u8; HUF_SYMBOLVALUE_MAX + 1],
    rank_val: &mut [u32; HUF_TABLELOG_MAX + 1],
    nb_symbols: u32,
    table_log: u32,
    target_table_log: u32,
) -> u32 {
    if table_log > target_table_log {
        return table_log;
    }
    if table_log < target_table_log {
        let scale = target_table_log - table_log;
        for weight in huff_weight.iter_mut().take(nb_symbols as usize) {
            if *weight != 0 {
                *weight += scale as u8;
            }
        }
        for rank in ((scale + 1)..=target_table_log).rev() {
            rank_val[rank as usize] = rank_val[(rank - scale) as usize];
        }
        for rank in 1..=scale {
            rank_val[rank as usize] = 0;
        }
    }
    target_table_log
}

/// Number of symbols that a fast loop decodes between two reloads of a stream.
const FAST_SYMBOLS: usize = 5;
/// Largest number of bytes that a reload in a fast loop consumes: seven leftover bits and the bits
/// of five symbols.
const FAST_RELOAD_BYTES: usize = (FAST_SYMBOLS * HUF_DECODER_FAST_TABLELOG).div_ceil(8);
/// Largest number of bytes that a fast loop writes to a segment between two reloads.
const FAST_X2_BYTES: usize = 2 * FAST_SYMBOLS;

/// A stream of a fast loop.
///
/// The next bits are the high bits of `bits`. The lowest set bit marks the end of the loaded bits.
#[derive(Clone, Copy, Debug)]
struct FastStream {
    /// Position of the loaded eight bytes in the source.
    position: usize,
    bits: u64,
}

impl FastStream {
    /// Loads the last eight bytes of the stream that ends at `end` and skips its end mark.
    fn new(src: &[u8], end: usize) -> Result<Self> {
        let position = end - 8;
        let last_byte = src[end - 1];
        if last_byte == 0 {
            return Err(ErrorCode::CorruptionDetected);
        }
        let bits_consumed = 8 - highbit32(u32::from(last_byte));
        Ok(Self {
            position,
            bits: (load_le64(src, position) | 1) << bits_consumed,
        })
    }

    /// Returns the table index of the next symbol.
    #[inline(always)]
    fn peek(&self) -> usize {
        (self.bits >> (64 - HUF_DECODER_FAST_TABLELOG)) as usize
    }

    /// Removes the next `nb_bits` bits.
    #[inline(always)]
    fn skip(&mut self, nb_bits: u8) {
        self.bits = self.bits.wrapping_shl(u32::from(nb_bits));
    }

    /// Decodes one symbol.
    #[inline(always)]
    fn decode_x1(&mut self, table: &DTableX1) -> u8 {
        let entry = table.entries[self.peek()];
        self.skip(entry.nb_bits);
        entry.byte
    }

    /// Writes one or two symbols to `segment` at `op`.
    #[inline(always)]
    fn decode_x2(&mut self, segment: &mut [u8], op: &mut usize, table: &DTableX2) {
        let entry = table.entries[self.peek()];
        self.skip(entry.nb_bits);
        segment[*op..*op + 2].copy_from_slice(&entry.sequence.to_le_bytes());
        *op += usize::from(entry.length);
    }

    /// Replaces the consumed bytes with earlier bytes of the source.
    #[inline(always)]
    fn reload(&mut self, src: &[u8]) {
        let consumed = self.bits.trailing_zeros();
        self.position -= (consumed >> 3) as usize;
        self.bits = (load_le64(src, self.position) | 1) << (consumed & 7);
    }
}

/// The four streams of a literals section for a fast loop.
#[derive(Clone, Copy, Debug)]
struct FastStreams {
    streams: [FastStream; 4],
    /// Start of each stream in the source.
    starts: [usize; 4],
    /// End of each stream in the source.
    ends: [usize; 4],
}

impl FastStreams {
    /// Returns `None` when a fast loop does not support the streams.
    fn new(dst_len: usize, src: &[u8], table_log: u8) -> Result<Option<Self>> {
        if usize::BITS != 64
            || dst_len == 0
            || src.len() < 10
            || usize::from(table_log) != HUF_DECODER_FAST_TABLELOG
        {
            return Ok(None);
        }

        let start1 = 6;
        let start2 = start1 + usize::from(read_le16(src)?);
        let start3 = start2 + usize::from(read_le16(&src[2..])?);
        let start4 = start3 + usize::from(read_le16(&src[4..])?);
        if start4 > src.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        let starts = [start1, start2, start3, start4];
        let ends = [start2, start3, start4, src.len()];
        if starts.iter().zip(ends).any(|(start, end)| end - start < 8)
            || dst_len.div_ceil(4) * 3 >= dst_len
        {
            return Ok(None);
        }

        let [end1, end2, end3, end4] = ends;
        Ok(Some(Self {
            streams: [
                FastStream::new(src, end1)?,
                FastStream::new(src, end2)?,
                FastStream::new(src, end3)?,
                FastStream::new(src, end4)?,
            ],
            starts,
            ends,
        }))
    }

    /// Returns the number of reloads that stay behind the start of every stream.
    #[inline(always)]
    fn safe_reloads(&self) -> usize {
        let [reloads1, reloads2, reloads3, reloads4] = [0, 1, 2, 3].map(|stream| {
            (self.streams[stream].position - self.starts[stream]) / FAST_RELOAD_BYTES
        });
        reloads1.min(reloads2).min(reloads3).min(reloads4)
    }

    /// Returns the bit stream of the remaining symbols of a stream.
    fn remaining<'a>(&self, src: &'a [u8], stream: usize) -> Result<BitDStream<'a>> {
        let FastStream { position, bits } = self.streams[stream];
        let start = self.starts[stream];
        BitDStream::from_loaded_container(
            &src[start..self.ends[stream]],
            position - start,
            bits.trailing_zeros(),
        )
    }
}

/// Splits the output of four streams into their segments.
fn split_segments(dst: &mut [u8]) -> [&mut [u8]; 4] {
    let segment_size = dst.len().div_ceil(4);
    let (segment1, rest) = dst.split_at_mut(segment_size);
    let (segment2, rest) = rest.split_at_mut(segment_size);
    let (segment3, segment4) = rest.split_at_mut(segment_size);
    [segment1, segment2, segment3, segment4]
}

/// Decompresses four streams, or returns `None` when the fast loop does not support them.
fn decompress4x1_fast(dst: &mut [u8], src: &[u8], table: &DTableX1) -> Result<Option<usize>> {
    let Some(mut fast) = FastStreams::new(dst.len(), src, table.table_log)? else {
        return Ok(None);
    };
    let [segment1, segment2, segment3, segment4] = split_segments(dst);
    let mut op = 0usize;

    loop {
        let iterations = min((segment4.len() - op) / FAST_SYMBOLS, fast.safe_reloads());
        if iterations == 0 {
            break;
        }
        let [stream1, stream2, stream3, stream4] = &mut fast.streams;
        let groups = segment1[op..]
            .as_chunks_mut::<FAST_SYMBOLS>()
            .0
            .iter_mut()
            .zip(segment2[op..].as_chunks_mut::<FAST_SYMBOLS>().0)
            .zip(segment3[op..].as_chunks_mut::<FAST_SYMBOLS>().0)
            .zip(segment4[op..].as_chunks_mut::<FAST_SYMBOLS>().0)
            .take(iterations);
        for (((group1, group2), group3), group4) in groups {
            for symbol in 0..FAST_SYMBOLS {
                group1[symbol] = stream1.decode_x1(table);
                group2[symbol] = stream2.decode_x1(table);
                group3[symbol] = stream3.decode_x1(table);
                group4[symbol] = stream4.decode_x1(table);
            }
            stream1.reload(src);
            stream2.reload(src);
            stream3.reload(src);
            stream4.reload(src);
        }
        op += iterations * FAST_SYMBOLS;
    }

    for (stream, segment) in [segment1, segment2, segment3, segment4]
        .into_iter()
        .enumerate()
    {
        let mut bit_d = fast.remaining(src, stream)?;
        decode_stream_x1(&mut segment[op..], &mut bit_d, table)?;
        if !bit_d.end_of_dstream() {
            return Err(ErrorCode::CorruptionDetected);
        }
    }
    Ok(Some(dst.len()))
}

/// Decompresses four streams, or returns `None` when the fast loop does not support them.
fn decompress4x2_fast(dst: &mut [u8], src: &[u8], table: &DTableX2) -> Result<Option<usize>> {
    let Some(mut fast) = FastStreams::new(dst.len(), src, table.table_log)? else {
        return Ok(None);
    };
    let [segment1, segment2, segment3, segment4] = split_segments(dst);
    let [mut op1, mut op2, mut op3, mut op4] = [0usize; 4];

    loop {
        let iterations = fast
            .safe_reloads()
            .min((segment1.len() - op1) / FAST_X2_BYTES)
            .min((segment2.len() - op2) / FAST_X2_BYTES)
            .min((segment3.len() - op3) / FAST_X2_BYTES)
            .min((segment4.len() - op4) / FAST_X2_BYTES);
        if iterations == 0 {
            break;
        }
        let [stream1, stream2, stream3, stream4] = &mut fast.streams;
        for _ in 0..iterations {
            for _ in 0..FAST_SYMBOLS {
                stream1.decode_x2(segment1, &mut op1, table);
                stream2.decode_x2(segment2, &mut op2, table);
                stream3.decode_x2(segment3, &mut op3, table);
            }
            stream4.decode_x2(segment4, &mut op4, table);
            stream4.decode_x2(segment4, &mut op4, table);
            stream1.reload(src);
            stream4.decode_x2(segment4, &mut op4, table);
            stream2.reload(src);
            stream4.decode_x2(segment4, &mut op4, table);
            stream3.reload(src);
            stream4.decode_x2(segment4, &mut op4, table);
            stream4.reload(src);
        }
    }

    for (stream, (segment, op)) in [
        (segment1, op1),
        (segment2, op2),
        (segment3, op3),
        (segment4, op4),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bit_d = fast.remaining(src, stream)?;
        decode_stream_x2(&mut segment[op..], &mut bit_d, table)?;
        if !bit_d.end_of_dstream() {
            return Err(ErrorCode::CorruptionDetected);
        }
    }
    Ok(Some(dst.len()))
}

/// Returns the entry that adds `symbol` as symbol number `level`.
fn build_delt_x2(symbol: u8, nb_bits: u32, base_seq: u16, level: u8) -> DeltX2 {
    let sequence = if level == 1 {
        u16::from(symbol)
    } else {
        base_seq | (u16::from(symbol) << 8)
    };
    DeltX2 {
        sequence,
        nb_bits: nb_bits as u8,
        length: level,
    }
}

/// Fills the entries of all symbols with one weight.
fn fill_dtable_x2_for_weight(
    entries: &mut [DeltX2; HUF_X2_MAX_TABLESIZE],
    start: usize,
    symbols: &[u8],
    nb_bits: u32,
    table_log: u32,
    base_seq: u16,
    level: u8,
) -> Result<()> {
    if nb_bits > table_log {
        return Err(ErrorCode::CorruptionDetected);
    }
    let length = 1usize << (table_log - nb_bits);
    let mut pos = start;
    for &symbol in symbols {
        let end = pos
            .checked_add(length)
            .ok_or(ErrorCode::CorruptionDetected)?;
        if end > entries.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        entries[pos..end].fill(build_delt_x2(symbol, nb_bits, base_seq, level));
        pos = end;
    }
    Ok(())
}

/// Fills the entries that start with one fixed symbol.
#[allow(clippy::too_many_arguments)]
fn fill_dtable_x2_level2(
    entries: &mut [DeltX2; HUF_X2_MAX_TABLESIZE],
    start: usize,
    target_log: u32,
    consumed_bits: u32,
    rank_val: &[u32; HUF_TABLELOG_MAX + 1],
    min_weight: usize,
    max_weight_exclusive: usize,
    sorted_symbols: &[u8; HUF_SYMBOLVALUE_MAX + 1],
    rank_start: &[u32; HUF_TABLELOG_MAX + 2],
    nb_bits_baseline: u32,
    base_seq: u16,
) -> Result<()> {
    if min_weight > 1 {
        let skip_size = rank_val
            .get(min_weight)
            .copied()
            .ok_or(ErrorCode::CorruptionDetected)? as usize;
        let end = start
            .checked_add(skip_size)
            .ok_or(ErrorCode::CorruptionDetected)?;
        if end > entries.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        entries[start..end].fill(build_delt_x2(base_seq as u8, consumed_bits, 0, 1));
    }

    for weight in min_weight..max_weight_exclusive {
        let begin = rank_start[weight] as usize;
        let end = rank_start[weight + 1] as usize;
        let nb_bits = nb_bits_baseline
            .checked_sub(weight as u32)
            .ok_or(ErrorCode::CorruptionDetected)?;
        let total_bits = nb_bits
            .checked_add(consumed_bits)
            .ok_or(ErrorCode::CorruptionDetected)?;
        let rank_pos = rank_val[weight] as usize;
        fill_dtable_x2_for_weight(
            entries,
            start
                .checked_add(rank_pos)
                .ok_or(ErrorCode::CorruptionDetected)?,
            &sorted_symbols[begin..end],
            total_bits,
            target_log,
            base_seq,
            2,
        )?;
    }
    Ok(())
}

/// Fills a double symbol table.
fn fill_dtable_x2(
    entries: &mut [DeltX2; HUF_X2_MAX_TABLESIZE],
    target_log: u32,
    sorted_symbols: &[u8; HUF_SYMBOLVALUE_MAX + 1],
    rank_start: &[u32; HUF_TABLELOG_MAX + 2],
    rank_val: &[[u32; HUF_TABLELOG_MAX + 1]; HUF_TABLELOG_MAX],
    max_weight: usize,
    nb_bits_baseline: u32,
) -> Result<()> {
    let scale_log = nb_bits_baseline as i32 - target_log as i32;
    let min_bits = nb_bits_baseline
        .checked_sub(max_weight as u32)
        .ok_or(ErrorCode::CorruptionDetected)?;
    let max_weight_exclusive = max_weight + 1;

    for weight in 1..max_weight_exclusive {
        let begin = rank_start[weight] as usize;
        let end = rank_start[weight + 1] as usize;
        let nb_bits = nb_bits_baseline
            .checked_sub(weight as u32)
            .ok_or(ErrorCode::CorruptionDetected)?;
        if target_log
            .checked_sub(nb_bits)
            .ok_or(ErrorCode::CorruptionDetected)?
            >= min_bits
        {
            let mut start = rank_val[0][weight] as usize;
            let length = 1usize << (target_log - nb_bits);
            let mut min_weight = nb_bits as i32 + scale_log;
            if min_weight < 1 {
                min_weight = 1;
            }
            let consumed = nb_bits as usize;
            if consumed >= rank_val.len() {
                return Err(ErrorCode::CorruptionDetected);
            }
            for &symbol in &sorted_symbols[begin..end] {
                fill_dtable_x2_level2(
                    entries,
                    start,
                    target_log,
                    nb_bits,
                    &rank_val[consumed],
                    min_weight as usize,
                    max_weight_exclusive,
                    sorted_symbols,
                    rank_start,
                    nb_bits_baseline,
                    u16::from(symbol),
                )?;
                start = start
                    .checked_add(length)
                    .ok_or(ErrorCode::CorruptionDetected)?;
            }
        } else {
            fill_dtable_x2_for_weight(
                entries,
                rank_val[0][weight] as usize,
                &sorted_symbols[begin..end],
                nb_bits,
                target_log,
                0,
                1,
            )?;
        }
    }

    Ok(())
}

/// Fills `dst` from one stream.
fn decode_stream_x1(dst: &mut [u8], bit_d: &mut BitDStream<'_>, table: &DTableX1) -> Result<usize> {
    let mut op = 0usize;

    if dst.len().saturating_sub(op) > 3 {
        while bit_d.reload() == BitDStreamStatus::Unfinished && op < dst.len() - 3 {
            if usize::BITS == 64 {
                dst[op] = decode_symbol_x1(bit_d, table)?;
                op += 1;
            }
            if usize::BITS == 64 || HUF_TABLELOG_MAX <= 12 {
                dst[op] = decode_symbol_x1(bit_d, table)?;
                op += 1;
            }
            if usize::BITS == 64 {
                dst[op] = decode_symbol_x1(bit_d, table)?;
                op += 1;
            }
            dst[op] = decode_symbol_x1(bit_d, table)?;
            op += 1;
        }
    } else {
        bit_d.reload();
    }

    if usize::BITS == 32 {
        while bit_d.reload() == BitDStreamStatus::Unfinished && op < dst.len() {
            dst[op] = decode_symbol_x1(bit_d, table)?;
            op += 1;
        }
    }

    while op < dst.len() {
        dst[op] = decode_symbol_x1(bit_d, table)?;
        op += 1;
    }

    Ok(op)
}

/// Decodes up to two symbols to `dst` at `op`.
fn decode_symbol_x2(
    dst: &mut [u8],
    op: &mut usize,
    bit_d: &mut BitDStream<'_>,
    table: &DTableX2,
) -> Result<()> {
    let value = bit_d.look_bits_fast(u32::from(table.table_log));
    let entry = *table
        .entries
        .get(value)
        .ok_or(ErrorCode::CorruptionDetected)?;
    let length = usize::from(entry.length);
    if length == 0 || length > 2 || *op + length > dst.len() {
        return Err(ErrorCode::CorruptionDetected);
    }
    dst[*op] = entry.sequence as u8;
    if length == 2 {
        dst[*op + 1] = (entry.sequence >> 8) as u8;
    }
    *op += length;
    bit_d.skip_bits(u32::from(entry.nb_bits));
    Ok(())
}

/// Writes one or two symbols to `dst` at `op`, where two bytes must be left.
#[inline(always)]
fn decode_symbol_x2_fast(
    dst: &mut [u8],
    op: &mut usize,
    bit_d: &mut BitDStream<'_>,
    table: &DTableX2,
) {
    let entry = table.entries[bit_d.look_bits_fast(u32::from(table.table_log))];
    dst[*op..*op + 2].copy_from_slice(&entry.sequence.to_le_bytes());
    *op += usize::from(entry.length);
    bit_d.skip_bits(u32::from(entry.nb_bits));
}

/// Decodes the last symbol of a stream to `dst` at `op`.
///
/// The table can give a second symbol from the zeros behind the last bit. Its bits do not count.
fn decode_last_symbol_x2(
    dst: &mut [u8],
    op: &mut usize,
    bit_d: &mut BitDStream<'_>,
    table: &DTableX2,
) -> Result<()> {
    let value = bit_d.look_bits_fast(u32::from(table.table_log));
    let entry = *table
        .entries
        .get(value)
        .ok_or(ErrorCode::CorruptionDetected)?;
    if entry.length == 0 {
        return Err(ErrorCode::CorruptionDetected);
    }
    if *op >= dst.len() {
        return Err(ErrorCode::CorruptionDetected);
    }
    dst[*op] = entry.sequence as u8;
    *op += 1;
    if entry.length == 1 {
        bit_d.skip_bits(u32::from(entry.nb_bits));
    } else {
        bit_d.skip_bits_clamped_to_end(u32::from(entry.nb_bits));
    }
    Ok(())
}

/// Fills `dst` from one stream.
fn decode_stream_x2(dst: &mut [u8], bit_d: &mut BitDStream<'_>, table: &DTableX2) -> Result<usize> {
    let mut op = 0usize;

    if dst.len().saturating_sub(op) >= size_of::<usize>() {
        if table.table_log <= 11 && usize::BITS == 64 {
            while bit_d.reload() == BitDStreamStatus::Unfinished && op < dst.len().saturating_sub(9)
            {
                decode_symbol_x2(dst, &mut op, bit_d, table)?;
                decode_symbol_x2(dst, &mut op, bit_d, table)?;
                decode_symbol_x2(dst, &mut op, bit_d, table)?;
                decode_symbol_x2(dst, &mut op, bit_d, table)?;
                decode_symbol_x2(dst, &mut op, bit_d, table)?;
            }
        } else {
            while bit_d.reload() == BitDStreamStatus::Unfinished
                && op < dst.len() - (size_of::<usize>() - 1)
            {
                if usize::BITS == 64 {
                    decode_symbol_x2(dst, &mut op, bit_d, table)?;
                }
                if usize::BITS == 64 || HUF_TABLELOG_MAX <= 12 {
                    decode_symbol_x2(dst, &mut op, bit_d, table)?;
                }
                if usize::BITS == 64 {
                    decode_symbol_x2(dst, &mut op, bit_d, table)?;
                }
                decode_symbol_x2(dst, &mut op, bit_d, table)?;
            }
        }
    } else {
        bit_d.reload();
    }

    if dst.len().saturating_sub(op) >= 2 {
        while bit_d.reload() == BitDStreamStatus::Unfinished && op <= dst.len() - 2 {
            decode_symbol_x2(dst, &mut op, bit_d, table)?;
        }

        while op <= dst.len() - 2 {
            decode_symbol_x2(dst, &mut op, bit_d, table)?;
        }
    }

    if op < dst.len() {
        decode_last_symbol_x2(dst, &mut op, bit_d, table)?;
    }

    Ok(op)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::{vec, vec::Vec};

    use super::*;

    /// Table header with codes of 4, 5, 8 and 11 bits for 45 symbols.
    fn table_header() -> Vec<u8> {
        let mut weights = Vec::new();
        for (count, weight) in [(8, 8u8), (14, 7), (15, 4), (7, 1)] {
            weights.resize(weights.len() + count, weight);
        }
        let mut header = vec![127 + weights.len() as u8];
        header.extend(weights.chunks(2).map(|pair| pair[0] << 4 | pair[1]));
        header
    }

    /// Returns both kinds of tables for `table_header`.
    fn tables() -> (DTableX1, DTableX2) {
        let header = table_header();
        let mut single = DTableX1::new();
        let mut double = DTableX2::new();
        assert_eq!(read_dtable_x1_into(&mut single, &header), Ok(header.len()));
        assert_eq!(read_dtable_x2_into(&mut double, &header), Ok(header.len()));
        (single, double)
    }

    /// Returns the next number of a pseudo random sequence.
    fn random(state: &mut u64) -> usize {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 33) as usize
    }

    /// Returns literals with the probabilities of the codes.
    fn literals(table: &DTableX1, length: usize, state: &mut u64) -> Vec<u8> {
        let entries = 1 << table.table_log;
        (0..length)
            .map(|_| table.entries[random(state) % entries].byte)
            .collect()
    }

    /// Encodes the literals of one stream.
    fn encode(table: &DTableX1, literals: &[u8]) -> Vec<u8> {
        let mut codes = [(0, 0); HUF_SYMBOLVALUE_MAX + 1];
        for (index, entry) in table.entries[..1 << table.table_log].iter().enumerate() {
            let code = index >> (table.table_log - entry.nb_bits);
            codes[usize::from(entry.byte)] = (code, entry.nb_bits);
        }
        let mut bits = Vec::new();
        for literal in literals.iter().rev() {
            let (code, nb_bits) = codes[usize::from(*literal)];
            bits.extend((0..nb_bits).map(|bit| (code >> bit) as u8 & 1));
        }
        bits.push(1);
        let to_byte = |bits: &[u8]| bits.iter().rev().fold(0, |byte, bit| byte << 1 | bit);
        bits.chunks(8).map(to_byte).collect()
    }

    /// Encodes literals as four streams.
    fn encode_streams(table: &DTableX1, literals: &[u8]) -> [Vec<u8>; 4] {
        let mut segments = literals.chunks(literals.len().div_ceil(4));
        [(); 4].map(|()| encode(table, segments.next().unwrap()))
    }

    /// Joins four streams behind their size table.
    fn join(streams: &[Vec<u8>; 4]) -> Vec<u8> {
        let mut payload = Vec::new();
        for stream in &streams[..3] {
            payload.extend_from_slice(&(stream.len() as u16).to_le_bytes());
        }
        payload.extend(streams.iter().flatten());
        payload
    }

    /// Decodes with the fast and the general loop of both table kinds and compares the results.
    ///
    /// Returns the results of the single and of the double symbol table.
    fn decode_all(
        tables: &(DTableX1, DTableX2),
        payload: &[u8],
        length: usize,
    ) -> [Result<Vec<u8>>; 2] {
        let run = |decode: &dyn Fn(&mut [u8]) -> Result<Option<usize>>| {
            let mut output = vec![0; length];
            let decoded = decode(&mut output);
            decoded.map(|decoded| decoded.map(|_| output))
        };
        let (single, double) = tables;
        let results = [
            [
                run(&|dst| decompress4x1_fast(dst, payload, single)),
                run(&|dst| decompress4x1_general(dst, payload, single).map(Some)),
                run(&|dst| decompress4x1_using_dtable(dst, payload, single).map(Some)),
            ],
            [
                run(&|dst| decompress4x2_fast(dst, payload, double)),
                run(&|dst| decompress4x2_general(dst, payload, double).map(Some)),
                run(&|dst| decompress4x2_using_dtable(dst, payload, double).map(Some)),
            ],
        ];
        results.map(|[fast, general, selected]| {
            if fast != Ok(None) {
                assert_eq!(fast, general);
            }
            assert_eq!(selected, general);
            general.map(Option::unwrap)
        })
    }

    #[test]
    fn fast_loops_support_valid_streams() {
        let tables = tables();
        let mut state = 1;
        for length in [120, 121, 122, 123, 1000, 5000] {
            let literals = literals(&tables.0, length, &mut state);
            let payload = join(&encode_streams(&tables.0, &literals));
            assert_eq!(
                decode_all(&tables, &payload, length),
                [Ok(literals.clone()), Ok(literals)]
            );
            let single = decompress4x1_fast(&mut vec![0; length], &payload, &tables.0);
            let double = decompress4x2_fast(&mut vec![0; length], &payload, &tables.1);
            let expected = Ok((usize::BITS == 64).then_some(length));
            assert_eq!([single, double], [expected, expected]);
        }
    }

    #[test]
    fn every_stream_ends_with_its_last_symbol() {
        let tables = tables();
        let corrupt = [
            Err(ErrorCode::CorruptionDetected),
            Err(ErrorCode::CorruptionDetected),
        ];
        let mut state = 2;
        for length in [200, 1000, 4003] {
            let literals = literals(&tables.0, length, &mut state);
            let valid = encode_streams(&tables.0, &literals);
            for stream in 0..4 {
                let mut without_mark = valid.clone();
                *without_mark[stream].last_mut().unwrap() = 0;
                let mut longer = valid.clone();
                longer[stream].insert(0, 0x5A);
                let mut much_longer = valid.clone();
                much_longer[stream].splice(0..0, [0x5A; 20]);
                let mut shorter = valid.clone();
                shorter[stream].remove(0);
                let segment = literals.chunks(length.div_ceil(4)).nth(stream).unwrap();
                let mut more_symbols = valid.clone();
                more_symbols[stream] = encode(&tables.0, &[segment, &segment[..2]].concat());
                let mut fewer_symbols = valid.clone();
                fewer_symbols[stream] = encode(&tables.0, &segment[..segment.len() - 2]);
                for streams in [
                    without_mark,
                    longer,
                    much_longer,
                    shorter,
                    more_symbols,
                    fewer_symbols,
                ] {
                    assert_eq!(decode_all(&tables, &join(&streams), length), corrupt);
                }
            }
        }
    }

    #[test]
    fn fast_and_general_loops_accept_the_same_streams() {
        let tables = tables();
        let mut state = 3;
        let mut accepted = [0; 2];
        let mut rejected = [0; 2];
        let runs = if cfg!(miri) { 40 } else { 20_000 };
        for run in 0..runs {
            let length = 40 + random(&mut state) % 400;
            let literals = literals(&tables.0, length, &mut state);
            let mut streams = encode_streams(&tables.0, &literals);
            let stream = &mut streams[random(&mut state) % 4];
            let position = random(&mut state) % stream.len();
            let near_start = random(&mut state) % stream.len().min(3);
            match run % 6 {
                0 => {}
                1 => stream[position] = random(&mut state) as u8,
                2 => stream[near_start] ^= 1 << (random(&mut state) % 8),
                3 => stream.insert(near_start, random(&mut state) as u8),
                4 => drop(stream.remove(near_start)),
                _ => *stream.last_mut().unwrap() = random(&mut state) as u8,
            }
            let mut payload = join(&streams);
            if random(&mut state).is_multiple_of(8) {
                let size = random(&mut state) % 3 * 2;
                payload[size] = payload[size].wrapping_add(random(&mut state) as u8 % 5);
            }
            for (kind, result) in decode_all(&tables, &payload, length).iter().enumerate() {
                match result {
                    Ok(_) => accepted[kind] += 1,
                    Err(_) => rejected[kind] += 1,
                }
            }
        }
        for count in accepted.into_iter().chain(rejected) {
            assert!(count > runs / 6);
        }
    }
}
