use super::{fse, hist};
use crate::{
    ErrorCode, Result,
    endian::{write_le16, write_usize},
    frame::ZSTD_BLOCKSIZE_MAX,
    hash::highbit32,
};

/// Largest number of bits in a code.
pub(super) const HUF_TABLELOG_MAX: usize = 12;
/// Largest number of bits in the codes of the encoder.
pub(super) const HUF_TABLELOG_DEFAULT: u32 = 11;
/// Largest symbol.
pub(super) const HUF_SYMBOLVALUE_MAX: usize = 255;
/// Largest number of literals.
pub(super) const HUF_BLOCKSIZE_MAX: usize = ZSTD_BLOCKSIZE_MAX;
/// Number of elements in a histogram.
pub(super) const HUF_COUNT_SIZE: usize = HUF_SYMBOLVALUE_MAX + 1;

/// Largest table log of the compressed weights.
const MAX_FSE_TABLELOG_FOR_HUFF_HEADER: u32 = 6;
/// Number of literals in a sample for the incompressible check.
const SUSPECT_INCOMPRESSIBLE_SAMPLE_SIZE: usize = 4096;
/// Smallest number of samples in a source for the incompressible check.
const SUSPECT_INCOMPRESSIBLE_SAMPLE_RATIO: usize = 10;
/// Number of buckets of the symbol sort.
const RANK_POSITION_TABLE_SIZE: usize = 192;
/// Number of buckets for the logarithm of large counts.
const RANK_POSITION_MAX_COUNT_LOG: u32 = 32;
/// First bucket for the logarithm of large counts.
const RANK_POSITION_LOG_BUCKETS_BEGIN: u32 =
    (RANK_POSITION_TABLE_SIZE as u32 - 1) - RANK_POSITION_MAX_COUNT_LOG - 1;
/// Smallest count without a bucket of its own.
const RANK_POSITION_DISTINCT_COUNT_CUTOFF: u32 =
    RANK_POSITION_LOG_BUCKETS_BEGIN + highbit32(RANK_POSITION_LOG_BUCKETS_BEGIN);
/// Index of the first inner node of the tree.
const START_NODE: usize = HUF_SYMBOLVALUE_MAX + 1;

/// Code of a symbol.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CElt {
    value: usize,
    nb_bits: u8,
}

impl CElt {
    /// Returns an empty code.
    const fn new() -> Self {
        Self {
            value: 0,
            nb_bits: 0,
        }
    }

    /// Sets the number of bits.
    fn set_nb_bits(&mut self, nb_bits: u8) {
        debug_assert!(usize::from(nb_bits) <= HUF_TABLELOG_MAX);
        self.nb_bits = nb_bits;
        self.value = 0;
    }

    /// Sets the bits of the code.
    fn set_value(&mut self, value: usize) {
        if self.nb_bits != 0 {
            debug_assert!(value >> self.nb_bits == 0);
            self.value = value << (usize::BITS as usize - usize::from(self.nb_bits));
        }
    }
}

/// Encoding table of the literals.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CTable {
    table_log: u8,
    max_symbol_value: u8,
    entries: [CElt; HUF_SYMBOLVALUE_MAX + 1],
}

impl CTable {
    /// Returns an empty table.
    const fn new() -> Self {
        Self {
            table_log: 0,
            max_symbol_value: 0,
            entries: [CElt::new(); HUF_SYMBOLVALUE_MAX + 1],
        }
    }

    /// Returns the size of the table.
    const fn header(&self) -> CTableHeader {
        CTableHeader {
            table_log: self.table_log,
            max_symbol_value: self.max_symbol_value,
        }
    }
}

/// Size of an encoding table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CTableHeader {
    table_log: u8,
    max_symbol_value: u8,
}

/// Whether a later block can reuse a table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RepeatMode {
    None,
    Check,
    Valid,
}

/// Encoding table and its reuse mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CTables {
    ctable: CTable,
    repeat_mode: RepeatMode,
}

impl CTables {
    /// Returns an empty table without reuse.
    pub(super) const fn new() -> Self {
        Self {
            ctable: CTable::new(),
            repeat_mode: RepeatMode::None,
        }
    }

    /// Returns the reuse mode.
    pub(super) const fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    /// Reads the table of a dictionary and returns its size.
    pub(super) fn from_dictionary(src: &[u8]) -> Result<(Self, usize)> {
        let mut ctable = CTable::new();
        let mut max_symbol_value = HUF_SYMBOLVALUE_MAX as u32;
        let (bytes_read, has_zero_weights) = read_ctable(&mut ctable, &mut max_symbol_value, src)
            .map_err(|_| ErrorCode::DictionaryCorrupted)?;

        let repeat_mode = if !has_zero_weights && max_symbol_value as usize == HUF_SYMBOLVALUE_MAX {
            RepeatMode::Valid
        } else {
            RepeatMode::Check
        };

        Ok((
            Self {
                ctable,
                repeat_mode,
            },
            bytes_read,
        ))
    }
}

/// Size of the compressed literals and use of the old table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CompressResult {
    pub(super) size: usize,
    pub(super) reused_table: bool,
}

/// Node of the Huffman tree.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Node {
    count: u32,
    parent: u16,
    byte: u8,
    nb_bits: u8,
}

/// First and next position of a bucket.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RankPos {
    base: u16,
    curr: u16,
}

/// Compresses literals. Size 0 means incompressible and size 1 one repeated byte.
#[allow(clippy::too_many_arguments)]
pub(super) fn compress_repeat(
    dst: &mut [u8],
    src: &[u8],
    single_stream: bool,
    prev_ctables: &CTables,
    next_ctables: &mut CTables,
    suspect_uncompressible: bool,
    count_workspace: &mut [u32],
    hist_workspace: &mut [u32],
) -> Result<CompressResult> {
    *next_ctables = prev_ctables.clone();
    if src.is_empty() || dst.is_empty() {
        return Ok(CompressResult {
            size: 0,
            reused_table: false,
        });
    }
    if src.len() > HUF_BLOCKSIZE_MAX {
        return Err(ErrorCode::SrcSizeWrong);
    }
    if count_workspace.len() < HUF_COUNT_SIZE {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }

    let mut repeat = prev_ctables.repeat_mode;

    if suspect_uncompressible
        && src.len() >= SUSPECT_INCOMPRESSIBLE_SAMPLE_SIZE * SUSPECT_INCOMPRESSIBLE_SAMPLE_RATIO
    {
        let sample_size = SUSPECT_INCOMPRESSIBLE_SAMPLE_SIZE;
        let mut max_symbol_value = HUF_SYMBOLVALUE_MAX as u32;
        let largest_begin =
            hist::count_simple(count_workspace, &mut max_symbol_value, &src[..sample_size])?;
        let mut max_symbol_value = HUF_SYMBOLVALUE_MAX as u32;
        let largest_end = hist::count_simple(
            count_workspace,
            &mut max_symbol_value,
            &src[src.len() - sample_size..],
        )?;
        if largest_begin + largest_end <= ((2 * sample_size) >> 7) + 4 {
            return Ok(CompressResult {
                size: 0,
                reused_table: false,
            });
        }
    }

    let mut max_symbol_value = HUF_SYMBOLVALUE_MAX as u32;
    let count = &mut count_workspace[..HUF_COUNT_SIZE];
    let largest = hist::count_wksp(count, &mut max_symbol_value, src, hist_workspace)?;
    if largest == src.len() {
        dst[0] = src[0];
        return Ok(CompressResult {
            size: 1,
            reused_table: false,
        });
    }
    if largest <= (src.len() >> 7) + 4 {
        return Ok(CompressResult {
            size: 0,
            reused_table: false,
        });
    }

    if repeat == RepeatMode::Check
        && !validate_ctable(&prev_ctables.ctable, count, max_symbol_value)
    {
        repeat = RepeatMode::None;
    }

    let huff_log = optimal_table_log(src.len(), max_symbol_value);
    let mut ctable = CTable::new();
    let max_bits = build_ctable(&mut ctable, count, max_symbol_value, huff_log)?;
    let huff_log = max_bits;

    let h_size = match write_ctable(dst, &ctable, max_symbol_value, huff_log) {
        Ok(size) => size,
        Err(ErrorCode::DstSizeTooSmall | ErrorCode::Generic) => {
            return Ok(CompressResult {
                size: 0,
                reused_table: false,
            });
        }
        Err(err) => return Err(err),
    };

    if repeat != RepeatMode::None {
        let old_size = estimate_compressed_size(&prev_ctables.ctable, count, max_symbol_value);
        let new_size = estimate_compressed_size(&ctable, count, max_symbol_value);
        if old_size <= h_size + new_size || h_size + 12 >= src.len() {
            let size = compress_using_repeat_table(dst, src, single_stream, &prev_ctables.ctable)?;
            return Ok(CompressResult {
                size,
                reused_table: size != 0,
            });
        }
    }

    if h_size + 12 >= src.len() {
        return Ok(CompressResult {
            size: 0,
            reused_table: false,
        });
    }

    let c_size = compress_ctable_internal(&mut dst[h_size..], src, single_stream, &ctable)?;
    if c_size == 0 {
        return Ok(CompressResult {
            size: 0,
            reused_table: false,
        });
    }
    let total = h_size
        .checked_add(c_size)
        .ok_or(ErrorCode::DstSizeTooSmall)?;
    if total >= src.len().saturating_sub(1) {
        return Ok(CompressResult {
            size: 0,
            reused_table: false,
        });
    }

    next_ctables.ctable = ctable;
    next_ctables.repeat_mode = RepeatMode::Check;
    Ok(CompressResult {
        size: total,
        reused_table: false,
    })
}

/// Returns the largest number of bits for a source.
fn optimal_table_log(src_size: usize, max_symbol_value: u32) -> u32 {
    fse::optimal_table_log_internal(HUF_TABLELOG_DEFAULT, src_size, max_symbol_value, 1)
}

/// Builds the table for a histogram and returns the number of bits of the longest code.
fn build_ctable(
    ctable: &mut CTable,
    count: &[u32],
    max_symbol_value: u32,
    max_nb_bits: u32,
) -> Result<u32> {
    let max_nb_bits = if max_nb_bits == 0 {
        HUF_TABLELOG_DEFAULT
    } else {
        max_nb_bits
    };
    if max_symbol_value as usize > HUF_SYMBOLVALUE_MAX {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }
    if max_nb_bits as usize > HUF_TABLELOG_MAX {
        return Err(ErrorCode::TableLogTooLarge);
    }

    let mut nodes = [Node::default(); 2 * (HUF_SYMBOLVALUE_MAX + 1)];
    let mut rank_position = [RankPos::default(); RANK_POSITION_TABLE_SIZE];

    huf_sort(&mut nodes, count, max_symbol_value, &mut rank_position);
    let non_null_rank = build_tree(&mut nodes, max_symbol_value)?;
    let max_nb_bits = set_max_height(&mut nodes, non_null_rank as u32, max_nb_bits);
    if max_nb_bits as usize > HUF_TABLELOG_MAX {
        return Err(ErrorCode::Generic);
    }
    build_ctable_from_tree(ctable, &nodes, non_null_rank, max_symbol_value, max_nb_bits);
    Ok(max_nb_bits)
}

/// Writes the weights of a table and returns the size of the header.
fn write_ctable(
    dst: &mut [u8],
    ctable: &CTable,
    max_symbol_value: u32,
    huff_log: u32,
) -> Result<usize> {
    if max_symbol_value as usize > HUF_SYMBOLVALUE_MAX {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }
    if huff_log as usize > HUF_TABLELOG_MAX {
        return Err(ErrorCode::TableLogTooLarge);
    }
    debug_assert_eq!(ctable.header().max_symbol_value, max_symbol_value as u8);
    debug_assert_eq!(ctable.header().table_log, huff_log as u8);
    if dst.is_empty() {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    let max_symbol_value = max_symbol_value as usize;
    let mut weights = [0u8; HUF_SYMBOLVALUE_MAX + 1];
    let mut bits_to_weight = [0u8; HUF_TABLELOG_MAX + 1];
    bits_to_weight[0] = 0;
    for (n, weight) in bits_to_weight
        .iter_mut()
        .enumerate()
        .take(huff_log as usize + 1)
        .skip(1)
    {
        *weight = (huff_log as usize + 1 - n) as u8;
    }
    for symbol in 0..max_symbol_value {
        weights[symbol] = bits_to_weight[get_nb_bits_from_ctable(ctable, symbol as u32) as usize];
    }

    let h_size = compress_weights(&mut dst[1..], &weights[..max_symbol_value])?;
    if h_size > 1 && h_size < max_symbol_value / 2 {
        dst[0] = h_size as u8;
        return Ok(h_size + 1);
    }

    if max_symbol_value > 128 {
        return Err(ErrorCode::Generic);
    }
    let raw_size = max_symbol_value
        .div_ceil(2)
        .checked_add(1)
        .ok_or(ErrorCode::DstSizeTooSmall)?;
    if dst.len() < raw_size {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[0] = 128u8 + (max_symbol_value as u8).wrapping_sub(1);
    weights[max_symbol_value] = 0;
    let mut n = 0usize;
    while n < max_symbol_value {
        dst[(n / 2) + 1] = (weights[n] << 4) + weights[n + 1];
        n += 2;
    }
    Ok(raw_size)
}

/// Compresses weights. Size 0 means incompressible and size 1 one repeated weight.
fn compress_weights(dst: &mut [u8], weights: &[u8]) -> Result<usize> {
    if weights.len() <= 1 {
        return Ok(0);
    }

    let mut count = [0u32; HUF_TABLELOG_MAX + 1];
    let mut max_symbol_value = HUF_TABLELOG_MAX as u32;
    let max_count = hist::count_simple(&mut count, &mut max_symbol_value, weights)?;
    if max_count == weights.len() {
        return Ok(1);
    }
    if max_count == 1 {
        return Ok(0);
    }

    let table_log = fse::optimal_table_log(
        MAX_FSE_TABLELOG_FOR_HUFF_HEADER,
        weights.len(),
        max_symbol_value,
    );
    let mut norm = [0i16; HUF_TABLELOG_MAX + 1];
    let table_log = fse::normalize_count(
        &mut norm,
        table_log,
        &count,
        weights.len(),
        max_symbol_value,
        false,
    )?;

    let mut op = fse::write_ncount(dst, &norm, max_symbol_value, table_log)?;
    let mut ctable = fse::CTable::new();
    ctable.build_from_norm(&norm, max_symbol_value, table_log)?;
    let c_size = fse::compress_using_ctable(&mut dst[op..], weights, &ctable)?;
    if c_size == 0 {
        return Ok(0);
    }
    op = op.checked_add(c_size).ok_or(ErrorCode::DstSizeTooSmall)?;
    Ok(op)
}

/// Reads a table and returns its size and whether a symbol has no code.
fn read_ctable(
    ctable: &mut CTable,
    max_symbol_value: &mut u32,
    src: &[u8],
) -> Result<(usize, bool)> {
    let stats = crate::decode::huf::read_stats(src)?;
    if stats.table_log as usize > HUF_TABLELOG_MAX {
        return Err(ErrorCode::TableLogTooLarge);
    }
    if stats.nb_symbols > max_symbol_value.saturating_add(1) {
        return Err(ErrorCode::MaxSymbolValueTooSmall);
    }

    *max_symbol_value = stats
        .nb_symbols
        .checked_sub(1)
        .ok_or(ErrorCode::CorruptionDetected)?;
    build_ctable_from_stats(ctable, &stats)?;
    Ok((stats.bytes_read, stats.rank_stats[0] > 0))
}

/// Builds the table for the weights of a header.
fn build_ctable_from_stats(
    ctable: &mut CTable,
    stats: &crate::decode::huf::ReadStats,
) -> Result<()> {
    let max_symbol_value = stats
        .nb_symbols
        .checked_sub(1)
        .ok_or(ErrorCode::CorruptionDetected)?;
    if max_symbol_value as usize > HUF_SYMBOLVALUE_MAX
        || stats.table_log as usize > HUF_TABLELOG_MAX
    {
        return Err(ErrorCode::CorruptionDetected);
    }

    ctable.entries.fill(CElt::new());
    ctable.table_log = stats.table_log as u8;
    ctable.max_symbol_value = max_symbol_value as u8;

    for symbol in 0..stats.nb_symbols as usize {
        let weight = stats.huff_weight[symbol];
        let nb_bits = if weight == 0 {
            0
        } else {
            stats
                .table_log
                .checked_add(1)
                .and_then(|bits| bits.checked_sub(u32::from(weight)))
                .ok_or(ErrorCode::CorruptionDetected)?
        };
        ctable.entries[symbol].set_nb_bits(nb_bits as u8);
    }

    let table_log = stats.table_log as usize;
    let mut nb_per_rank = [0u16; HUF_TABLELOG_MAX + 2];
    for symbol in 0..stats.nb_symbols as usize {
        nb_per_rank[usize::from(ctable.entries[symbol].nb_bits)] += 1;
    }

    let mut val_per_rank = [0u16; HUF_TABLELOG_MAX + 2];
    let mut min = 0u16;
    for rank in (1..=table_log).rev() {
        val_per_rank[rank] = min;
        min = min.wrapping_add(nb_per_rank[rank]) >> 1;
    }

    for entry in &mut ctable.entries[..stats.nb_symbols as usize] {
        let nb_bits = usize::from(entry.nb_bits);
        entry.set_value(usize::from(val_per_rank[nb_bits]));
        val_per_rank[nb_bits] = val_per_rank[nb_bits].wrapping_add(1);
    }

    Ok(())
}

/// Compresses one or four streams, or returns 0 when `dst` is too small.
fn compress_ctable_internal(
    dst: &mut [u8],
    src: &[u8],
    single_stream: bool,
    ctable: &CTable,
) -> Result<usize> {
    if single_stream {
        compress1x_using_ctable(dst, src, ctable)
    } else {
        compress4x_using_ctable(dst, src, ctable)
    }
}

/// Compresses with an old table, or returns 0 without a gain.
fn compress_using_repeat_table(
    dst: &mut [u8],
    src: &[u8],
    single_stream: bool,
    ctable: &CTable,
) -> Result<usize> {
    let c_size = compress_ctable_internal(dst, src, single_stream, ctable)?;
    if c_size == 0 || c_size >= src.len().saturating_sub(1) {
        return Ok(0);
    }
    Ok(c_size)
}

/// Returns the size of the streams for a histogram.
fn estimate_compressed_size(ctable: &CTable, count: &[u32], max_symbol_value: u32) -> usize {
    let mut nb_bits = 0usize;
    for (symbol, &count) in count.iter().enumerate().take(max_symbol_value as usize + 1) {
        nb_bits += get_nb_bits_from_ctable(ctable, symbol as u32) as usize * count as usize;
    }
    nb_bits >> 3
}

/// Returns whether a table has a code for all symbols of a histogram.
fn validate_ctable(ctable: &CTable, count: &[u32], max_symbol_value: u32) -> bool {
    if usize::from(ctable.max_symbol_value) < max_symbol_value as usize {
        return false;
    }
    for (symbol, &count) in count.iter().enumerate().take(max_symbol_value as usize + 1) {
        if count != 0 && get_nb_bits_from_ctable(ctable, symbol as u32) == 0 {
            return false;
        }
    }
    true
}

/// Returns the number of bits in the code of a symbol, or 0 without a code.
fn get_nb_bits_from_ctable(ctable: &CTable, symbol_value: u32) -> u32 {
    if symbol_value > u32::from(ctable.header().max_symbol_value) {
        return 0;
    }
    u32::from(ctable.entries[symbol_value as usize].nb_bits)
}

/// Compresses a single stream, or returns 0 when `dst` is too small.
fn compress1x_using_ctable(dst: &mut [u8], src: &[u8], ctable: &CTable) -> Result<usize> {
    let mut stream = match HufCStream::new(dst) {
        Ok(stream) => stream,
        Err(ErrorCode::DstSizeTooSmall) => return Ok(0),
        Err(err) => return Err(err),
    };

    for &symbol in src.iter().rev() {
        stream.encode_symbol(symbol, ctable)?;
        stream.flush_bits();
    }
    stream.close()
}

/// Compresses four streams, or returns 0 when `dst` is too small.
fn compress4x_using_ctable(dst: &mut [u8], src: &[u8], ctable: &CTable) -> Result<usize> {
    let segment_size = src.len().div_ceil(4);
    if dst.len() < 6 + 1 + 1 + 1 + size_of::<usize>() || src.len() < 12 {
        return Ok(0);
    }

    let mut op = 6usize;
    let mut ip = 0usize;
    for segment in 0..3 {
        let c_size = compress1x_using_ctable(&mut dst[op..], &src[ip..ip + segment_size], ctable)?;
        if c_size == 0 || c_size > u16::MAX as usize {
            return Ok(0);
        }
        write_le16(&mut dst[segment * 2..], c_size as u16)?;
        op = op.checked_add(c_size).ok_or(ErrorCode::DstSizeTooSmall)?;
        ip += segment_size;
    }

    let c_size = compress1x_using_ctable(&mut dst[op..], &src[ip..], ctable)?;
    if c_size == 0 || c_size > u16::MAX as usize {
        return Ok(0);
    }
    op = op.checked_add(c_size).ok_or(ErrorCode::DstSizeTooSmall)?;
    Ok(op)
}

/// A writer of a Huffman stream.
struct HufCStream<'a> {
    dst: &'a mut [u8],
    bit_container: usize,
    bit_pos: usize,
    ptr: usize,
    end_ptr: usize,
}

impl<'a> HufCStream<'a> {
    /// Starts a stream in `dst`, which must be larger than a container.
    fn new(dst: &'a mut [u8]) -> Result<Self> {
        if dst.len() <= size_of::<usize>() {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        let end_ptr = dst.len() - size_of::<usize>();
        Ok(Self {
            dst,
            bit_container: 0,
            bit_pos: 0,
            ptr: 0,
            end_ptr,
        })
    }

    /// Adds the code of a symbol.
    fn encode_symbol(&mut self, symbol: u8, ctable: &CTable) -> Result<()> {
        if usize::from(symbol) > usize::from(ctable.max_symbol_value) {
            return Err(ErrorCode::MaxSymbolValueTooLarge);
        }
        let entry = ctable.entries[usize::from(symbol)];
        if entry.nb_bits == 0 {
            return Err(ErrorCode::CorruptionDetected);
        }
        self.add_bits(entry);
        Ok(())
    }

    /// Adds a code.
    fn add_bits(&mut self, entry: CElt) {
        let nb_bits = usize::from(entry.nb_bits);
        debug_assert!(nb_bits <= HUF_TABLELOG_MAX);
        debug_assert!((self.bit_pos & 0xFF) + nb_bits <= usize::BITS as usize);
        self.bit_container >>= nb_bits;
        self.bit_container |= entry.value;
        self.bit_pos += nb_bits;
    }

    /// Writes the full bytes of the container.
    fn flush_bits(&mut self) {
        let nb_bits = self.bit_pos & 0xFF;
        if nb_bits == 0 {
            return;
        }
        let nb_bytes = nb_bits >> 3;
        let bit_container = self.bit_container >> (usize::BITS as usize - nb_bits);
        debug_assert!(self.ptr <= self.end_ptr);
        write_usize(&mut self.dst[self.ptr..], bit_container);
        self.ptr += nb_bytes;
        if self.ptr > self.end_ptr {
            self.ptr = self.end_ptr;
        }
        self.bit_pos &= 7;
    }

    /// Writes the end mark and returns the size of the stream, or 0 when `dst` is too small.
    fn close(mut self) -> Result<usize> {
        let mut end_mark = CElt::new();
        end_mark.set_nb_bits(1);
        end_mark.set_value(1);
        self.add_bits(end_mark);
        self.flush_bits();
        if self.ptr >= self.end_ptr {
            return Ok(0);
        }
        Ok(self.ptr + usize::from((self.bit_pos & 0xFF) > 0))
    }
}

/// Sorts the symbols by their count, largest first.
fn huf_sort(
    nodes: &mut [Node; 2 * (HUF_SYMBOLVALUE_MAX + 1)],
    count: &[u32],
    max_symbol_value: u32,
    rank_position: &mut [RankPos; RANK_POSITION_TABLE_SIZE],
) {
    let max_symbol_value1 = max_symbol_value as usize + 1;
    rank_position.fill(RankPos::default());

    for &count in count.iter().take(max_symbol_value1) {
        let lower_rank = huf_get_index(count) as usize;
        debug_assert!(lower_rank < RANK_POSITION_TABLE_SIZE - 1);
        rank_position[lower_rank].base += 1;
    }

    for n in (1..RANK_POSITION_TABLE_SIZE).rev() {
        rank_position[n - 1].base += rank_position[n].base;
        rank_position[n - 1].curr = rank_position[n - 1].base;
    }

    for (symbol, &count) in count.iter().take(max_symbol_value1).enumerate() {
        let rank = huf_get_index(count) as usize + 1;
        let pos = usize::from(rank_position[rank].curr);
        rank_position[rank].curr += 1;
        node_mut(nodes, pos as isize).count = count;
        node_mut(nodes, pos as isize).byte = symbol as u8;
    }

    for position in rank_position
        .iter()
        .take(RANK_POSITION_TABLE_SIZE - 1)
        .skip(RANK_POSITION_DISTINCT_COUNT_CUTOFF as usize)
    {
        let bucket_size = usize::from(position.curr) - usize::from(position.base);
        let bucket_start = usize::from(position.base);
        if bucket_size > 1 {
            let start = node_index(bucket_start as isize);
            simple_quick_sort(&mut nodes[start..start + bucket_size]);
        }
    }
}

/// Builds the tree and returns the index of the last symbol with a count.
fn build_tree(
    nodes: &mut [Node; 2 * (HUF_SYMBOLVALUE_MAX + 1)],
    max_symbol_value: u32,
) -> Result<usize> {
    let mut non_null_rank = max_symbol_value as isize;
    while non_null_rank >= 0 && node(nodes, non_null_rank).count == 0 {
        non_null_rank -= 1;
    }
    if non_null_rank < 1 {
        return Err(ErrorCode::Generic);
    }

    let mut low_s = non_null_rank;
    let node_root = START_NODE as isize + low_s - 1;
    let mut low_n = START_NODE as isize;
    let mut node_nb = START_NODE as isize;

    let count = node(nodes, low_s).count + node(nodes, low_s - 1).count;
    node_mut(nodes, node_nb).count = count;
    node_mut(nodes, low_s).parent = node_nb as u16;
    node_mut(nodes, low_s - 1).parent = node_nb as u16;
    node_nb += 1;
    low_s -= 2;

    for n in node_nb..=node_root {
        node_mut(nodes, n).count = 1u32 << 30;
    }
    node_mut(nodes, -1).count = 1u32 << 31;

    while node_nb <= node_root {
        let n1 = if node(nodes, low_s).count < node(nodes, low_n).count {
            let selected = low_s;
            low_s -= 1;
            selected
        } else {
            let selected = low_n;
            low_n += 1;
            selected
        };
        let n2 = if node(nodes, low_s).count < node(nodes, low_n).count {
            let selected = low_s;
            low_s -= 1;
            selected
        } else {
            let selected = low_n;
            low_n += 1;
            selected
        };
        node_mut(nodes, node_nb).count = node(nodes, n1).count + node(nodes, n2).count;
        node_mut(nodes, n1).parent = node_nb as u16;
        node_mut(nodes, n2).parent = node_nb as u16;
        node_nb += 1;
    }

    node_mut(nodes, node_root).nb_bits = 0;
    let mut n = node_root - 1;
    while n >= START_NODE as isize {
        let parent = node(nodes, n).parent as isize;
        node_mut(nodes, n).nb_bits = node(nodes, parent).nb_bits + 1;
        n -= 1;
    }
    for n in 0..=non_null_rank {
        let parent = node(nodes, n).parent as isize;
        node_mut(nodes, n).nb_bits = node(nodes, parent).nb_bits + 1;
    }

    Ok(non_null_rank as usize)
}

/// Limits the length of the codes and returns the length of the longest code.
fn set_max_height(
    nodes: &mut [Node; 2 * (HUF_SYMBOLVALUE_MAX + 1)],
    last_non_null: u32,
    target_nb_bits: u32,
) -> u32 {
    let largest_bits = u32::from(node(nodes, last_non_null as isize).nb_bits);
    if largest_bits <= target_nb_bits {
        return largest_bits;
    }

    let base_cost = 1i32 << (largest_bits - target_nb_bits);
    let mut total_cost = 0i32;
    let mut n = last_non_null as isize;
    while u32::from(node(nodes, n).nb_bits) > target_nb_bits {
        total_cost += base_cost - (1i32 << (largest_bits - u32::from(node(nodes, n).nb_bits)));
        node_mut(nodes, n).nb_bits = target_nb_bits as u8;
        n -= 1;
    }
    while u32::from(node(nodes, n).nb_bits) == target_nb_bits {
        n -= 1;
    }

    total_cost >>= largest_bits - target_nb_bits;
    let no_symbol = 0xF0F0_F0F0u32;
    let mut rank_last = [no_symbol; HUF_TABLELOG_MAX + 2];

    let mut current_nb_bits = target_nb_bits;
    let mut pos = n;
    while pos >= 0 {
        let nb_bits = u32::from(node(nodes, pos).nb_bits);
        if nb_bits < current_nb_bits {
            current_nb_bits = nb_bits;
            rank_last[(target_nb_bits - current_nb_bits) as usize] = pos as u32;
        }
        pos -= 1;
    }

    while total_cost > 0 {
        let mut n_bits_to_decrease = highbit32(total_cost as u32) + 1;
        while n_bits_to_decrease > 1 {
            let high_pos = rank_last[n_bits_to_decrease as usize];
            let low_pos = rank_last[n_bits_to_decrease as usize - 1];
            if high_pos == no_symbol {
                n_bits_to_decrease -= 1;
                continue;
            }
            if low_pos == no_symbol {
                break;
            }
            let high_total = node(nodes, high_pos as isize).count;
            let low_total = 2 * node(nodes, low_pos as isize).count;
            if high_total <= low_total {
                break;
            }
            n_bits_to_decrease -= 1;
        }
        while n_bits_to_decrease <= HUF_TABLELOG_MAX as u32
            && rank_last[n_bits_to_decrease as usize] == no_symbol
        {
            n_bits_to_decrease += 1;
        }

        let rank_index = n_bits_to_decrease as usize;
        total_cost -= 1 << (n_bits_to_decrease - 1);
        let pos = rank_last[rank_index] as isize;
        node_mut(nodes, pos).nb_bits += 1;

        if rank_last[rank_index - 1] == no_symbol {
            rank_last[rank_index - 1] = rank_last[rank_index];
        }
        if rank_last[rank_index] == 0 {
            rank_last[rank_index] = no_symbol;
        } else {
            rank_last[rank_index] -= 1;
            let prev = rank_last[rank_index] as isize;
            if u32::from(node(nodes, prev).nb_bits) != target_nb_bits - n_bits_to_decrease {
                rank_last[rank_index] = no_symbol;
            }
        }
    }

    while total_cost < 0 {
        if rank_last[1] == no_symbol {
            while u32::from(node(nodes, n).nb_bits) == target_nb_bits {
                n -= 1;
            }
            node_mut(nodes, n + 1).nb_bits -= 1;
            rank_last[1] = (n + 1) as u32;
            total_cost += 1;
            continue;
        }
        let pos = rank_last[1] as isize + 1;
        node_mut(nodes, pos).nb_bits -= 1;
        rank_last[1] += 1;
        total_cost += 1;
    }

    target_nb_bits
}

/// Assigns the codes for the lengths in the tree.
fn build_ctable_from_tree(
    ctable: &mut CTable,
    nodes: &[Node; 2 * (HUF_SYMBOLVALUE_MAX + 1)],
    non_null_rank: usize,
    max_symbol_value: u32,
    max_nb_bits: u32,
) {
    let mut nb_per_rank = [0u16; HUF_TABLELOG_MAX + 1];
    let mut val_per_rank = [0u16; HUF_TABLELOG_MAX + 1];
    let alphabet_size = max_symbol_value as usize + 1;

    ctable.entries.fill(CElt::new());
    for n in 0..=non_null_rank {
        nb_per_rank[usize::from(node(nodes, n as isize).nb_bits)] += 1;
    }

    let mut min_value = 0u16;
    for rank in (1..=max_nb_bits as usize).rev() {
        val_per_rank[rank] = min_value;
        min_value += nb_per_rank[rank];
        min_value >>= 1;
    }

    for n in 0..alphabet_size {
        let symbol = usize::from(node(nodes, n as isize).byte);
        ctable.entries[symbol].set_nb_bits(node(nodes, n as isize).nb_bits);
    }
    for entry in &mut ctable.entries[..alphabet_size] {
        let nb_bits = usize::from(entry.nb_bits);
        entry.set_value(usize::from(val_per_rank[nb_bits]));
        val_per_rank[nb_bits] += 1;
    }

    ctable.table_log = max_nb_bits as u8;
    ctable.max_symbol_value = max_symbol_value as u8;
}

/// Sorts nodes by their count, largest first.
fn simple_quick_sort(nodes: &mut [Node]) {
    /// Largest number of nodes for the insertion sort.
    const INSERTION_SORT_THRESHOLD: usize = 8;
    if nodes.len() <= 1 {
        return;
    }
    if nodes.len() - 1 < INSERTION_SORT_THRESHOLD {
        insertion_sort(nodes);
        return;
    }

    let mut low = 0usize;
    let mut high = nodes.len() - 1;
    while low < high {
        let idx = quick_sort_partition(nodes, low, high);
        if idx - low < high - idx {
            if idx > 0 {
                simple_quick_sort(&mut nodes[low..idx]);
            }
            low = idx + 1;
        } else {
            simple_quick_sort(&mut nodes[idx + 1..=high]);
            if idx == 0 {
                break;
            }
            high = idx - 1;
        }
    }
}

/// Sorts a few nodes by their count, largest first.
fn insertion_sort(nodes: &mut [Node]) {
    for i in 1..nodes.len() {
        let key = nodes[i];
        let mut j = i;
        while j > 0 && nodes[j - 1].count < key.count {
            nodes[j] = nodes[j - 1];
            j -= 1;
        }
        nodes[j] = key;
    }
}

/// Splits nodes at the count of the last one and returns its new position.
fn quick_sort_partition(nodes: &mut [Node], low: usize, high: usize) -> usize {
    let pivot = nodes[high].count;
    let mut i = low;
    for j in low..high {
        if nodes[j].count > pivot {
            nodes.swap(i, j);
            i += 1;
        }
    }
    nodes.swap(i, high);
    i
}

/// Returns the bucket of a count.
fn huf_get_index(count: u32) -> u32 {
    if count < RANK_POSITION_DISTINCT_COUNT_CUTOFF {
        count
    } else {
        highbit32(count) + RANK_POSITION_LOG_BUCKETS_BEGIN
    }
}

/// Returns the array index of a tree index, which starts at -1.
fn node_index(index: isize) -> usize {
    (index + 1) as usize
}

/// Returns the node at a tree index.
fn node(nodes: &[Node; 2 * (HUF_SYMBOLVALUE_MAX + 1)], index: isize) -> Node {
    nodes[node_index(index)]
}

/// Returns the node at a tree index for a change.
fn node_mut(nodes: &mut [Node; 2 * (HUF_SYMBOLVALUE_MAX + 1)], index: isize) -> &mut Node {
    &mut nodes[node_index(index)]
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUF_TEST_CTABLE_BOUND: usize = 129;
    use crate::{decompress, encode::Parameters, frame::ZSTD_BLOCKHEADERSIZE};

    #[test]
    fn compresses_huf_payload_decodable_as_literal_block() {
        let mut src = [0u8; 384];
        for (idx, byte) in src.iter_mut().enumerate() {
            *byte = match idx % 8 {
                0..=4 => b'a',
                5 | 6 => b'b',
                _ => b'c',
            };
        }
        let mut payload = [0u8; 512];
        let mut count_workspace = [0u32; HUF_COUNT_SIZE];
        let mut hist_workspace = [0u32; hist::HIST_WKSP_SIZE_U32];

        let prev_ctables = CTables::new();
        let mut next_ctables = CTables::new();
        let result = compress_repeat(
            &mut payload,
            &src,
            false,
            &prev_ctables,
            &mut next_ctables,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();
        let c_size = result.size;

        assert!(c_size > 1);
        let mut dtable = crate::decode::huf::DTable::new();
        let h_size = crate::decode::huf::read_dtable_into(
            &mut dtable,
            &payload[..c_size],
            src.len(),
            c_size,
        )
        .unwrap();
        crate::decode::huf::decompress4x_using_dtable(
            &mut [0u8; 384],
            &payload[h_size..c_size],
            &dtable,
        )
        .unwrap();
        let mut frame = [0u8; 1024];
        let params = Parameters::default();
        let mut op =
            super::super::write_frame_header(&mut frame, &params, Some(src.len() as u64), 0)
                .unwrap();
        let block_header = op;
        op += ZSTD_BLOCKHEADERSIZE;
        let block_start = op;
        let lh = 3usize;
        frame[op..op + lh].fill(0);
        op += lh;
        frame[op..op + c_size].copy_from_slice(&payload[..c_size]);
        op += c_size;
        frame[op] = 0;
        op += 1;
        let lhc = 2u32 + (1 << 2) + ((src.len() as u32) << 4) + ((c_size as u32) << 14);
        frame[block_start] = lhc as u8;
        frame[block_start + 1] = (lhc >> 8) as u8;
        frame[block_start + 2] = (lhc >> 16) as u8;
        super::super::write_block_header(
            &mut frame[block_header..],
            true,
            2,
            (op - block_start) as u32,
        )
        .unwrap();

        let mut decoded = [0u8; 384];
        let mut workspace = [0u8; ZSTD_BLOCKSIZE_MAX];
        let decoded_size = decompress(&mut decoded, &frame[..op], &mut workspace).unwrap();
        assert_eq!(decoded_size, src.len());
        assert_eq!(decoded, src);
    }

    #[test]
    fn compressed_weights_round_trip_through_huf_stats_reader() {
        let max_symbol_value = 179u32;
        let mut counts = [0u32; HUF_COUNT_SIZE];
        for (symbol, count) in counts
            .iter_mut()
            .enumerate()
            .take(max_symbol_value as usize + 1)
        {
            *count = match symbol % 17 {
                0..=7 => 128,
                8..=12 => 64,
                13..=15 => 16,
                _ => 4,
            };
        }
        let mut ctable = CTable::new();
        let huff_log =
            build_ctable(&mut ctable, &counts, max_symbol_value, HUF_TABLELOG_DEFAULT).unwrap();
        let mut bits_to_weight = [0u8; HUF_TABLELOG_MAX + 1];
        for (n, weight) in bits_to_weight
            .iter_mut()
            .enumerate()
            .take(huff_log as usize + 1)
            .skip(1)
        {
            *weight = (huff_log as usize + 1 - n) as u8;
        }
        let mut weights = [0u8; HUF_SYMBOLVALUE_MAX + 1];
        for symbol in 0..max_symbol_value as usize {
            weights[symbol] = bits_to_weight[usize::from(ctable.entries[symbol].nb_bits)];
        }
        let mut header = [0u8; 128];

        let c_size =
            compress_weights(&mut header[1..], &weights[..max_symbol_value as usize]).unwrap();
        assert!(c_size > 1);
        header[0] = c_size as u8;
        let mut weight_counts = [0u32; HUF_TABLELOG_MAX + 1];
        let mut max_weight = HUF_TABLELOG_MAX as u32;
        let max_count = hist::count_simple(
            &mut weight_counts,
            &mut max_weight,
            &weights[..max_symbol_value as usize],
        )
        .unwrap();
        let table_log = fse::optimal_table_log(
            MAX_FSE_TABLELOG_FOR_HUFF_HEADER,
            max_symbol_value as usize,
            max_weight,
        );
        let mut norm = [0i16; HUF_TABLELOG_MAX + 1];
        let table_log = fse::normalize_count(
            &mut norm,
            table_log,
            &weight_counts,
            max_symbol_value as usize,
            max_weight,
            false,
        )
        .unwrap();

        let mut decoded_weights = [0u8; HUF_SYMBOLVALUE_MAX];
        let decoded_size = crate::decode::fse::decompress(
            &mut decoded_weights,
            &header[1..c_size + 1],
            MAX_FSE_TABLELOG_FOR_HUFF_HEADER,
        )
        .unwrap();
        assert_eq!(
            decoded_size,
            max_symbol_value as usize,
            "c_size={c_size} max_weight={max_weight} max_count={max_count} counts={:?} table_log={table_log} norm={:?}",
            &weight_counts[..max_weight as usize + 1],
            &norm[..max_weight as usize + 1]
        );
        assert_eq!(
            &decoded_weights[..max_symbol_value as usize],
            &weights[..max_symbol_value as usize]
        );

        let stats = crate::decode::huf::read_stats(&header[..c_size + 1]).unwrap();
        assert_eq!(stats.bytes_read, c_size + 1);
        assert_eq!(
            &stats.huff_weight[..max_symbol_value as usize],
            &weights[..max_symbol_value as usize]
        );
    }

    #[test]
    fn write_ctable_uses_fse_compressed_weights_for_large_alphabet() {
        let max_symbol_value = 179u32;
        let mut counts = [0u32; HUF_COUNT_SIZE];
        for (symbol, count) in counts
            .iter_mut()
            .enumerate()
            .take(max_symbol_value as usize + 1)
        {
            *count = match symbol % 17 {
                0..=7 => 128,
                8..=12 => 64,
                13..=15 => 16,
                _ => 4,
            };
        }
        let mut ctable = CTable::new();
        let huff_log =
            build_ctable(&mut ctable, &counts, max_symbol_value, HUF_TABLELOG_DEFAULT).unwrap();
        let mut header = [0u8; 128];

        let h_size = write_ctable(&mut header, &ctable, max_symbol_value, huff_log).unwrap();

        assert!(header[0] < 128);
        let stats = crate::decode::huf::read_stats(&header[..h_size]).unwrap();
        assert_eq!(stats.bytes_read, h_size);
        assert_eq!(stats.nb_symbols, max_symbol_value + 1);
        let mut bits_to_weight = [0u8; HUF_TABLELOG_MAX + 1];
        for (n, weight) in bits_to_weight
            .iter_mut()
            .enumerate()
            .take(huff_log as usize + 1)
            .skip(1)
        {
            *weight = (huff_log as usize + 1 - n) as u8;
        }
        for symbol in 0..=max_symbol_value as usize {
            assert_eq!(
                stats.huff_weight[symbol],
                bits_to_weight[usize::from(ctable.entries[symbol].nb_bits)]
            );
        }
    }

    #[test]
    fn read_ctable_round_trip_preserves_inclusive_max_symbol_value() {
        let max_symbol_value = 128u32;
        let mut counts = [0u32; HUF_COUNT_SIZE];
        for (symbol, count) in counts
            .iter_mut()
            .enumerate()
            .take(max_symbol_value as usize + 1)
        {
            *count = 1 + ((symbol * 13) & 31) as u32;
        }

        let mut ctable = CTable::new();
        let huff_log =
            build_ctable(&mut ctable, &counts, max_symbol_value, HUF_TABLELOG_DEFAULT).unwrap();
        let mut header = [0u8; HUF_TEST_CTABLE_BOUND];

        let h_size = write_ctable(&mut header, &ctable, max_symbol_value, huff_log).unwrap();

        let mut loaded = CTable::new();
        let mut loaded_max_symbol_value = HUF_SYMBOLVALUE_MAX as u32;
        let (read_size, has_zero_weights) =
            read_ctable(&mut loaded, &mut loaded_max_symbol_value, &header[..h_size]).unwrap();

        assert_eq!(read_size, h_size);
        assert!(!has_zero_weights);
        assert_eq!(loaded.header().table_log, ctable.header().table_log);
        assert_eq!(loaded.header().max_symbol_value, max_symbol_value as u8);
        assert_eq!(loaded_max_symbol_value, max_symbol_value);
        for symbol in 0..=max_symbol_value {
            assert_eq!(
                get_nb_bits_from_ctable(&loaded, symbol),
                get_nb_bits_from_ctable(&ctable, symbol),
                "symbol={symbol}"
            );
        }
        assert_eq!(get_nb_bits_from_ctable(&loaded, max_symbol_value + 1), 0);
    }

    #[test]
    fn write_ctable_uses_raw_weights_for_small_effective_alphabet() {
        let max_symbol_value = 3u32;
        let counts = {
            let mut counts = [0u32; HUF_COUNT_SIZE];
            counts[0] = 40;
            counts[1] = 20;
            counts[2] = 10;
            counts[3] = 5;
            counts
        };
        let mut ctable = CTable::new();
        let huff_log =
            build_ctable(&mut ctable, &counts, max_symbol_value, HUF_TABLELOG_DEFAULT).unwrap();
        let mut header = [0u8; HUF_TEST_CTABLE_BOUND];

        let h_size = write_ctable(&mut header, &ctable, max_symbol_value, huff_log).unwrap();

        assert_eq!(header[0], 128 + (max_symbol_value as u8 - 1));
        let mut loaded = CTable::new();
        let mut loaded_max_symbol_value = HUF_SYMBOLVALUE_MAX as u32;
        let (read_size, _) =
            read_ctable(&mut loaded, &mut loaded_max_symbol_value, &header[..h_size]).unwrap();
        assert_eq!(read_size, h_size);
        assert_eq!(loaded_max_symbol_value, max_symbol_value);
        for symbol in 0..=max_symbol_value {
            assert_eq!(
                get_nb_bits_from_ctable(&loaded, symbol),
                get_nb_bits_from_ctable(&ctable, symbol)
            );
        }
    }

    #[test]
    fn suspect_uncompressible_sampling_can_skip_full_huf_count() {
        let mut src =
            [b'a'; SUSPECT_INCOMPRESSIBLE_SAMPLE_SIZE * SUSPECT_INCOMPRESSIBLE_SAMPLE_RATIO];
        for idx in 0..SUSPECT_INCOMPRESSIBLE_SAMPLE_SIZE {
            src[idx] = (idx & 0xFF) as u8;
            let tail = src.len() - SUSPECT_INCOMPRESSIBLE_SAMPLE_SIZE + idx;
            src[tail] = (idx & 0xFF) as u8;
        }
        let mut dst = [0u8; 42_000];
        let prev_huf = CTables::new();
        let mut next_huf = CTables::new();
        let mut count_workspace = [0u32; HUF_COUNT_SIZE];
        let mut hist_workspace = [0u32; hist::HIST_WKSP_SIZE_U32];

        let skipped = compress_repeat(
            &mut dst,
            &src,
            false,
            &prev_huf,
            &mut next_huf,
            true,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();
        assert_eq!(skipped.size, 0);

        let compressed = compress_repeat(
            &mut dst,
            &src,
            false,
            &prev_huf,
            &mut next_huf,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();
        assert!(compressed.size > 0);
    }
}
