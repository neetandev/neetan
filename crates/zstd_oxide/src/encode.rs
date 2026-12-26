//! Zstandard encode implementation.

mod bitstream;
mod fast;
mod fse;
mod hist;
mod huf;
mod literals;
mod presplit;
mod rows;
mod seq;
mod workspace;

use core::{cmp::min, mem::swap};

use crate::{
    ErrorCode, Result,
    endian::{read_le32, write_le16, write_le32, write_le64},
    frame::{
        ZSTD_BLOCKHEADERSIZE, ZSTD_BLOCKSIZE_MAX, ZSTD_CONTENTSIZE_UNKNOWN,
        ZSTD_FRAMEHEADERSIZE_MAX, ZSTD_FRAMEIDSIZE, ZSTD_MAGIC_DICTIONARY, ZSTD_MAGICNUMBER,
        ZSTD_WINDOWLOG_ABSOLUTEMIN, ZSTD_WINDOWLOG_MAX,
    },
    hash::{highbit32, xxh64},
};

/// Smallest hash log.
const ZSTD_HASHLOG_MIN: u32 = 6;
/// Smallest window log.
const ZSTD_WINDOWLOG_MIN: u32 = 10;
/// Largest hash log.
const ZSTD_HASHLOG_MAX: u32 = if ZSTD_WINDOWLOG_MAX < 30 {
    ZSTD_WINDOWLOG_MAX
} else {
    30
};
/// Smallest chain log.
const ZSTD_CHAINLOG_MIN: u32 = ZSTD_HASHLOG_MIN;
/// Largest chain log.
const ZSTD_CHAINLOG_MAX: u32 = if usize::BITS == 32 { 29 } else { 30 };
/// Smallest search log.
const ZSTD_SEARCHLOG_MIN: u32 = 1;
/// Largest search log.
const ZSTD_SEARCHLOG_MAX: u32 = ZSTD_WINDOWLOG_MAX - 1;
/// Smallest number of bytes in a searched match.
const ZSTD_MINMATCH_MIN: u32 = 3;
/// Largest number of bytes in a searched match.
const ZSTD_MINMATCH_MAX: u32 = 7;
/// Largest target length.
const ZSTD_TARGETLENGTH_MAX: u32 = ZSTD_BLOCKSIZE_MAX as u32;
/// Number of literals for each sequence that hints at incompressible literals.
const SUSPECT_UNCOMPRESSIBLE_LITERAL_RATIO: usize = 20;
/// Smallest position after an overflow correction.
const ZSTD_WINDOW_START_INDEX: usize = 2;
/// Position that triggers an overflow correction.
const ZSTD_CURRENT_MAX: usize = if usize::BITS == 64 {
    3500 * (1 << 20)
} else {
    2000 * (1 << 20)
};
/// Exclusive limit of the input size.
const ZSTD_MAX_INPUT_SIZE: usize = if usize::BITS == 64 {
    0xFF00_FF00_FF00_FF00u64 as usize
} else {
    0xFF00_FF00usize
};
/// Smallest block that the encoder tries to compress.
const MIN_COMPRESSIBLE_BLOCK_SIZE: usize = 7;
/// Whether a frame declares its content size.
const FRAME_CONTENT_SIZE_FLAG: bool = true;
/// Number of bytes of the checksum at the end of a frame.
const FRAME_CHECKSUM_SIZE: usize = 4;
/// Whether a frame declares its dictionary ID.
const FRAME_DICT_ID_FLAG: bool = true;

/// Default one-shot compression level.
pub const DEFAULT_LEVEL: u8 = 9;
/// Lowest accepted compression level.
pub const MIN_LEVEL: u8 = 1;
/// Highest accepted compression level.
pub const MAX_LEVEL: u8 = 22;

/// Options for one-shot compression.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodeOptions {
    /// Compression level used only to select the maximum history window.
    pub level: u8,
    /// Whether the frame ends with a checksum of its content.
    pub checksum: bool,
}

impl EncodeOptions {
    /// Default compression options. The frame ends with a checksum.
    pub const DEFAULT: Self = Self {
        level: DEFAULT_LEVEL,
        checksum: true,
    };
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Use of the parameters in connection with a dictionary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CParamMode {
    NoAttach,
    Attach,
    Create,
}

/// Returns the parameters with the given values.
const fn cp(
    window_log: u32,
    chain_log: u32,
    hash_log: u32,
    search_log: u32,
    min_match: u32,
    target_length: u32,
) -> CompressionParameters {
    CompressionParameters {
        window_log,
        chain_log,
        hash_log,
        search_log,
        min_match,
        target_length,
    }
}

/// Core compression parameters selected by level or set explicitly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CompressionParameters {
    /// Maximum back-reference window size as a base-2 logarithm.
    pub window_log: u32,
    /// Chain table size as a base-2 logarithm.
    pub chain_log: u32,
    /// Hash table size as a base-2 logarithm.
    pub hash_log: u32,
    /// Search effort as a base-2 logarithm.
    pub search_log: u32,
    /// Minimum match length searched by the parser.
    pub min_match: u32,
    /// Lazy2 target length.
    pub target_length: u32,
}

#[cfg(test)]
impl CompressionParameters {
    /// Returns the parameters of a level for the size of the input and the dictionary.
    fn for_level(level: u8, src_size: u64, dict_size: usize) -> Self {
        let options = EncodeOptions {
            level,
            ..EncodeOptions::DEFAULT
        };
        fixed_level9_cparams(options, src_size, dict_size, CParamMode::NoAttach).unwrap()
    }
}

#[cfg(test)]
impl Default for CompressionParameters {
    fn default() -> Self {
        Self::for_level(DEFAULT_LEVEL, ZSTD_CONTENTSIZE_UNKNOWN, 0)
    }
}

/// Reduces the window and the tables to the size of the input and the dictionary.
fn adjust_cparams_internal(
    mut cparams: CompressionParameters,
    mut src_size: u64,
    mut dict_size: usize,
    mode: CParamMode,
) -> CompressionParameters {
    /// Assumed input size for a dictionary without a known input size.
    const MIN_SRC_SIZE: u64 = 513;
    let max_window_resize = 1u64 << (ZSTD_WINDOWLOG_MAX - 1);

    match mode {
        CParamMode::NoAttach => {}
        CParamMode::Create => {
            if dict_size != 0 && src_size == ZSTD_CONTENTSIZE_UNKNOWN {
                src_size = MIN_SRC_SIZE;
            }
        }
        CParamMode::Attach => {
            dict_size = 0;
        }
    }

    if src_size <= max_window_resize && dict_size as u64 <= max_window_resize {
        let t_size = (src_size + dict_size as u64) as u32;
        let hash_size_min = 1u32 << ZSTD_HASHLOG_MIN;
        let src_log = if t_size < hash_size_min {
            ZSTD_HASHLOG_MIN
        } else {
            highbit32(t_size - 1) + 1
        };
        if cparams.window_log > src_log {
            cparams.window_log = src_log;
        }
    }

    if src_size != ZSTD_CONTENTSIZE_UNKNOWN {
        let dict_and_window_log =
            dict_and_window_log(cparams.window_log, src_size, dict_size as u64);
        let cycle_log = cycle_log(cparams.chain_log);
        if cparams.hash_log > dict_and_window_log + 1 {
            cparams.hash_log = dict_and_window_log + 1;
        }
        if cycle_log > dict_and_window_log {
            cparams.chain_log -= cycle_log - dict_and_window_log;
        }
    }

    if cparams.window_log < ZSTD_WINDOWLOG_MIN {
        cparams.window_log = ZSTD_WINDOWLOG_MIN;
    }

    cparams
}

/// Returns the log of a window that also covers the dictionary.
fn dict_and_window_log(window_log: u32, src_size: u64, dict_size: u64) -> u32 {
    if dict_size == 0 {
        return window_log;
    }
    let max_window_size = 1u64 << ZSTD_WINDOWLOG_MAX;
    let window_size = 1u64 << window_log;
    let dict_and_window_size = dict_size.saturating_add(window_size);
    if window_size >= dict_size.saturating_add(src_size) {
        window_log
    } else if dict_and_window_size >= max_window_size {
        ZSTD_WINDOWLOG_MAX
    } else {
        highbit32(dict_and_window_size as u32 - 1) + 1
    }
}

/// Returns the log of the number of positions in a table cycle.
fn cycle_log(hash_log: u32) -> u32 {
    hash_log
}

/// Returns the number of bytes in the window.
fn window_size(window_log: u32) -> usize {
    1usize << window_log.min(usize::BITS - 1)
}

/// Subtracts `correction` from a window limit.
fn reduce_window_index(index: usize, correction: usize) -> usize {
    if index < correction.saturating_add(ZSTD_WINDOW_START_INDEX) {
        ZSTD_WINDOW_START_INDEX
    } else {
        index - correction
    }
}

/// Complete compression parameters of a frame.
#[cfg_attr(test, derive(Default))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Parameters {
    /// Core compression parameters.
    pub c_params: CompressionParameters,
    /// Whether the frame ends with a checksum of its content.
    pub checksum: bool,
}

/// Returns the parameters for `options`.
fn parameters_for_options(
    options: EncodeOptions,
    src_size: u64,
    dict_size: usize,
    mode: CParamMode,
) -> Result<Parameters> {
    let c_params = fixed_level9_cparams(options, src_size, dict_size, mode)?;
    Ok(Parameters {
        c_params,
        checksum: options.checksum,
    })
}

/// Returns the parameters of level 9 with the window of the level in `options`.
fn fixed_level9_cparams(
    options: EncodeOptions,
    src_size: u64,
    dict_size: usize,
    mode: CParamMode,
) -> Result<CompressionParameters> {
    let window_log = window_log_for_level(options.level)?;
    let cparams = fixed_lazy2_cparams(window_log);
    Ok(adjust_cparams_internal(cparams, src_size, dict_size, mode))
}

/// Returns the parameters of level 9 with another window.
const fn fixed_lazy2_cparams(window_log: u32) -> CompressionParameters {
    cp(window_log, 20, 21, 4, 5, 16)
}

/// Returns the window log of a level.
fn window_log_for_level(level: u8) -> Result<u32> {
    if !(MIN_LEVEL..=MAX_LEVEL).contains(&level) {
        return Err(ErrorCode::ParameterOutOfBound);
    }
    Ok(match level {
        1 => 19,
        2 => 20,
        3..=8 => 21,
        9..=16 => 22,
        17..=19 => 23,
        20 => 25,
        21 => 26,
        22 => 27,
        _ => unreachable!(),
    })
}

impl Parameters {
    /// Returns the parameters adjusted to the size of the input and the dictionary.
    fn resolved_c_params(
        &self,
        src_size_hint: u64,
        dict_size: usize,
        mode: CParamMode,
    ) -> CompressionParameters {
        adjust_cparams_internal(self.c_params, src_size_hint, dict_size, mode)
    }

    /// Returns the parameters for one frame.
    fn applied_for_frame(&self, src_size: usize, dict: ActiveDictionary<'_, '_>) -> Parameters {
        let mode = self.cparam_mode_for_dictionary(dict.prepared, src_size);
        let selected = self.resolved_c_params(src_size as u64, dict.size, mode);
        let c_params = self.prepared_dictionary_cparams(
            dict.prepared,
            selected,
            src_size as u64,
            dict.size,
            mode,
        );
        Self {
            c_params,
            checksum: self.checksum,
        }
    }

    /// Takes the table sizes of a prepared dictionary and the window of `selected`.
    fn prepared_dictionary_cparams(
        &self,
        cdict: Option<&PreparedCDict<'_>>,
        selected: CompressionParameters,
        src_size_hint: u64,
        dict_size: usize,
        mode: CParamMode,
    ) -> CompressionParameters {
        let Some(cdict) = cdict.filter(|cdict| cdict.loaded_dict_end != 0) else {
            return selected;
        };

        let mut c_params = if mode == CParamMode::Attach {
            adjust_cparams_internal(cdict.c_params, src_size_hint, dict_size, CParamMode::Attach)
        } else {
            cdict.c_params
        };
        c_params.window_log = selected.window_log;
        c_params
    }

    /// Returns whether a frame attaches the tables of the prepared dictionary.
    fn cparam_mode_for_dictionary(
        &self,
        cdict: Option<&PreparedCDict<'_>>,
        pledged_src_size: usize,
    ) -> CParamMode {
        if cdict
            .is_some_and(|cdict| should_attach_prepared_dict_match_state(cdict, pledged_src_size))
        {
            CParamMode::Attach
        } else {
            CParamMode::NoAttach
        }
    }
}

/// Prepared dictionary state for repeated one-shot compression.
#[derive(Debug)]
pub struct EncodeDictionary<'a> {
    dict: &'a [u8],
    dict_content_offset: usize,
    options: EncodeOptions,
    dict_id: u32,
    dict_entropy: Option<DictionaryEntropy>,
    prepared: PreparedCDict<'a>,
}

impl<'a> EncodeDictionary<'a> {
    /// Prepares a raw or full Zstandard dictionary for repeated compression.
    pub fn new(dict: &'a [u8], options: EncodeOptions, workspace: &'a mut [u8]) -> Result<Self> {
        let params = parameters_for_options(
            options,
            ZSTD_CONTENTSIZE_UNKNOWN,
            dict.len(),
            CParamMode::Create,
        )?;
        check_parameters(&params)?;
        let loaded = load_dictionary_for_compression(dict)?;
        let prepared = prepare_cdict_tables(loaded.content, &params, workspace)?;
        Ok(Self {
            dict,
            dict_content_offset: dictionary_content_offset(dict, loaded.content),
            options,
            dict_id: loaded.dict_id,
            dict_entropy: loaded.entropy,
            prepared,
        })
    }

    /// Returns the dictionary ID, or zero for raw content dictionaries.
    pub const fn dict_id(&self) -> u32 {
        self.dict_id
    }

    /// Returns the dictionary content.
    pub fn dict_content(&self) -> &'a [u8] {
        &self.dict[self.dict_content_offset..]
    }
}

/// Match finder tables that hold the content of a dictionary.
#[derive(Debug)]
struct PreparedCDict<'a> {
    c_params: CompressionParameters,
    hash_table: &'a [u32],
    tag_table: &'a [u8],
    history: &'a [u8],
    loaded_dict_end: usize,
    next_to_update: usize,
}

/// Limits of the positions that a match can refer to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CompressionWindow {
    low_limit: usize,
    dict_limit: usize,
    loaded_dict_end: usize,
    nb_overflow_corrections: u32,
}

impl CompressionWindow {
    /// Returns the window at the start of a frame behind a prefix.
    const fn new(prefix_len: usize) -> Self {
        Self {
            low_limit: 0,
            dict_limit: prefix_len,
            loaded_dict_end: prefix_len,
            nb_overflow_corrections: 0,
        }
    }

    /// Returns the window at the start of a frame with an attached dictionary.
    const fn new_dict_match_state(prefix_len: usize) -> Self {
        Self {
            low_limit: prefix_len,
            dict_limit: prefix_len,
            loaded_dict_end: prefix_len,
            nb_overflow_corrections: 0,
        }
    }

    /// Drops the dictionary when the window has passed it.
    fn check_dict_validity(&mut self, block_end: usize, window_log: u32) {
        let max_distance = window_size(window_log);
        if self.loaded_dict_end != 0
            && (block_end > self.loaded_dict_end.saturating_add(max_distance)
                || self.loaded_dict_end != self.dict_limit)
        {
            self.loaded_dict_end = 0;
        }
    }

    /// Raises the limits to the distance of the window.
    fn enforce_max_distance(&mut self, block_start: usize, window_log: u32) {
        let max_distance = window_size(window_log);
        if block_start > self.loaded_dict_end.saturating_add(max_distance) {
            self.low_limit = self.low_limit.max(block_start - max_distance);
            if self.dict_limit < self.low_limit {
                self.dict_limit = self.low_limit;
            }
            self.loaded_dict_end = 0;
        }
    }

    /// Returns whether the positions must be reduced.
    fn needs_overflow_correction(&self, current_end: usize) -> bool {
        current_end > ZSTD_CURRENT_MAX
    }

    /// Reduces the limits and returns the number to subtract from all positions.
    fn correct_overflow(
        &mut self,
        c_params: &CompressionParameters,
        current_start: usize,
    ) -> Result<u32> {
        let cycle_log = cycle_log(c_params.chain_log);
        let cycle_size = 1usize
            .checked_shl(cycle_log)
            .ok_or(ErrorCode::ParameterOutOfBound)?;
        let max_distance = window_size(c_params.window_log);
        let cycle_mask = cycle_size - 1;
        let current_cycle = current_start & cycle_mask;
        let current_cycle_correction = if current_cycle < ZSTD_WINDOW_START_INDEX {
            cycle_size.max(ZSTD_WINDOW_START_INDEX)
        } else {
            0
        };
        let new_current = current_cycle
            .checked_add(current_cycle_correction)
            .and_then(|value| value.checked_add(max_distance.max(cycle_size)))
            .ok_or(ErrorCode::SrcSizeWrong)?;
        if current_start <= new_current {
            return Err(ErrorCode::SrcSizeWrong);
        }
        let correction = current_start - new_current;
        let correction_u32 = u32::try_from(correction).map_err(|_| ErrorCode::SrcSizeWrong)?;

        self.low_limit = reduce_window_index(self.low_limit, correction);
        self.dict_limit = reduce_window_index(self.dict_limit, correction);
        self.loaded_dict_end = 0;
        self.nb_overflow_corrections = self.nb_overflow_corrections.wrapping_add(1);
        Ok(correction_u32)
    }

    /// Returns whether a part of the window lies before the prefix.
    const fn has_ext_dict(self) -> bool {
        self.low_limit < self.dict_limit
    }
}

/// The dictionary of one frame.
#[derive(Clone, Copy, Debug)]
struct ActiveDictionary<'content, 'prepared> {
    content: &'content [u8],
    size: usize,
    dict_id: u32,
    entropy: Option<&'content DictionaryEntropy>,
    prepared: Option<&'prepared PreparedCDict<'prepared>>,
}

/// Returns an output size that suffices for every input of `src_size` bytes.
pub fn compress_bound(src_size: usize) -> Result<usize> {
    if src_size >= ZSTD_MAX_INPUT_SIZE {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let margin = if src_size < (128 << 10) {
        ((128 << 10) - src_size) >> 11
    } else {
        0
    };
    src_size
        .checked_add(src_size >> 8)
        .and_then(|size| size.checked_add(margin))
        .ok_or(ErrorCode::SrcSizeWrong)
}

/// Returns a workspace size that suffices for an input of `max_src_size` bytes.
///
/// `dict_size` is the size of the whole dictionary, or 0 without a dictionary.
pub fn compress_workspace_bound(
    options: EncodeOptions,
    max_src_size: usize,
    dict_size: usize,
) -> Result<usize> {
    if max_src_size >= ZSTD_MAX_INPUT_SIZE {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let params = parameters_for_options(
        options,
        max_src_size as u64,
        dict_size,
        CParamMode::NoAttach,
    )?;
    let requested_bound =
        compress_workspace_bound_for_cparams(&params.c_params, max_src_size, dict_size)?;
    let selected_cparams = fixed_level9_cparams(
        options,
        max_src_size as u64,
        dict_size,
        CParamMode::NoAttach,
    )?;
    let selected_bound =
        compress_workspace_bound_for_cparams(&selected_cparams, max_src_size, dict_size)?;
    let attached_bound = if dict_size == 0 {
        selected_bound
    } else {
        let attached_cparams =
            fixed_level9_cparams(options, max_src_size as u64, dict_size, CParamMode::Attach)?;
        compress_workspace_bound_for_cparams(&attached_cparams, max_src_size, dict_size)?
    };
    Ok(requested_bound.max(selected_bound).max(attached_bound))
}

/// Returns the workspace size for the given parameters.
fn compress_workspace_bound_for_cparams(
    c_params: &CompressionParameters,
    max_src_size: usize,
    dict_size: usize,
) -> Result<usize> {
    workspace::workspace_bound(c_params, max_src_size, dict_size)
}

/// Returns a workspace size that suffices to prepare a dictionary of `dict_size` bytes.
pub fn encode_dictionary_workspace_bound(
    options: EncodeOptions,
    dict_size: usize,
) -> Result<usize> {
    let params = parameters_for_options(
        options,
        ZSTD_CONTENTSIZE_UNKNOWN,
        dict_size,
        CParamMode::Create,
    )?;
    check_parameters(&params)?;
    workspace::cdict_workspace_bound(&params.c_params, dict_size)
}

/// Compresses `src` into `dst` with the default options and returns the size of the frame.
///
/// `dst` needs the size of the frame header and of raw blocks for all of `src`, and 4 bytes for a
/// checksum. `compress_bound` always gives enough space. A smaller `dst` can give
/// `ErrorCode::DstSizeTooSmall`, also when the compressed frame would fit.
pub fn compress(dst: &mut [u8], src: &[u8], workspace: &mut [u8]) -> Result<usize> {
    compress_with_options(dst, src, EncodeOptions::DEFAULT, workspace)
}

/// Compresses `src` into `dst` with explicit options and returns the size of the frame.
///
/// `dst` needs the size of the frame header and of raw blocks for all of `src`, and 4 bytes for a
/// checksum. `compress_bound` always gives enough space. A smaller `dst` can give
/// `ErrorCode::DstSizeTooSmall`, also when the compressed frame would fit.
pub fn compress_with_options(
    dst: &mut [u8],
    src: &[u8],
    options: EncodeOptions,
    workspace: &mut [u8],
) -> Result<usize> {
    compress_using_dict(dst, src, &[], options, workspace)
}

/// Writes one frame.
fn compress_frame(
    dst: &mut [u8],
    src: &[u8],
    params: Parameters,
    dict: ActiveDictionary<'_, '_>,
    workspace: &mut [u8],
) -> Result<usize> {
    let params = params.applied_for_frame(src.len(), dict);
    check_parameters(&params)?;
    let checksum_size = if params.checksum {
        FRAME_CHECKSUM_SIZE
    } else {
        0
    };
    let total = encoded_frame_header_size(&params, Some(src.len() as u64), dict.dict_id)
        .checked_add(raw_blocks_bound(src.len(), block_size_max(&params))?)
        .and_then(|size| size.checked_add(checksum_size))
        .ok_or(ErrorCode::DstSizeTooSmall)?;
    if dst.len() < total {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    let mut op = write_frame_header(dst, &params, Some(src.len() as u64), dict.dict_id)?;
    op += write_frame_blocks_compressing(
        &mut dst[op..],
        src,
        dict.content,
        &params,
        dict.entropy,
        dict.prepared,
        workspace,
    )?;
    if params.checksum {
        let checksum = dst
            .get_mut(op..op + FRAME_CHECKSUM_SIZE)
            .ok_or(ErrorCode::DstSizeTooSmall)?;
        write_le32(checksum, xxh64(src, 0) as u32)?;
        op += FRAME_CHECKSUM_SIZE;
    }
    Ok(op)
}

/// Compresses `src` into `dst` with a raw or full dictionary and returns the size of the frame.
///
/// `dst` needs the size of the frame header and of raw blocks for all of `src`, and 4 bytes for a
/// checksum. `compress_bound` always gives enough space. A smaller `dst` can give
/// `ErrorCode::DstSizeTooSmall`, also when the compressed frame would fit.
pub fn compress_using_dict(
    dst: &mut [u8],
    src: &[u8],
    dict: &[u8],
    options: EncodeOptions,
    workspace: &mut [u8],
) -> Result<usize> {
    let loaded = load_dictionary_for_compression(dict)?;
    let params =
        parameters_for_options(options, src.len() as u64, dict.len(), CParamMode::NoAttach)?;
    compress_frame(
        dst,
        src,
        params,
        ActiveDictionary {
            content: loaded.content,
            size: dict.len(),
            dict_id: loaded.dict_id,
            entropy: loaded.entropy.as_ref(),
            prepared: None,
        },
        workspace,
    )
}

/// Compresses `src` into `dst` with a prepared dictionary and returns the size of the frame.
///
/// `dst` needs the size of the frame header and of raw blocks for all of `src`, and 4 bytes for a
/// checksum. `compress_bound` always gives enough space. A smaller `dst` can give
/// `ErrorCode::DstSizeTooSmall`, also when the compressed frame would fit.
pub fn compress_using_prepared_dict(
    dst: &mut [u8],
    src: &[u8],
    dict: &EncodeDictionary<'_>,
    workspace: &mut [u8],
) -> Result<usize> {
    let params = parameters_for_options(
        dict.options,
        src.len() as u64,
        dict.dict.len(),
        CParamMode::NoAttach,
    )?;
    compress_frame(
        dst,
        src,
        params,
        ActiveDictionary {
            content: dict.dict_content(),
            size: dict.dict.len(),
            dict_id: dict.dict_id,
            entropy: dict.dict_entropy.as_ref(),
            prepared: Some(&dict.prepared),
        },
        workspace,
    )
}

/// Checks that a parameter lies in its range.
fn check_u32(value: u32, min_value: u32, max_value: u32) -> Result<()> {
    if value < min_value || value > max_value {
        return Err(ErrorCode::ParameterOutOfBound);
    }
    Ok(())
}

/// Checks the ranges of the compression parameters.
fn check_cparams(cparams: &CompressionParameters) -> Result<()> {
    check_u32(cparams.window_log, ZSTD_WINDOWLOG_MIN, ZSTD_WINDOWLOG_MAX)?;
    check_u32(cparams.chain_log, ZSTD_CHAINLOG_MIN, ZSTD_CHAINLOG_MAX)?;
    check_u32(cparams.hash_log, ZSTD_HASHLOG_MIN, ZSTD_HASHLOG_MAX)?;
    check_u32(cparams.search_log, ZSTD_SEARCHLOG_MIN, ZSTD_SEARCHLOG_MAX)?;
    check_u32(cparams.min_match, ZSTD_MINMATCH_MIN, ZSTD_MINMATCH_MAX)?;
    check_u32(cparams.target_length, 0, ZSTD_TARGETLENGTH_MAX)?;
    Ok(())
}

/// Checks the ranges of all parameters.
fn check_parameters(params: &Parameters) -> Result<()> {
    check_cparams(&params.c_params)
}

/// Returns the largest content of a block.
fn block_size_max(params: &Parameters) -> usize {
    let window_size = frame_window_size(params);
    let window_size = if window_size > usize::MAX as u64 {
        usize::MAX
    } else {
        window_size as usize
    };
    min(ZSTD_BLOCKSIZE_MAX, window_size)
}

/// Returns the size of the frame header.
fn encoded_frame_header_size(
    params: &Parameters,
    content_size: Option<u64>,
    dict_id: u32,
) -> usize {
    let content_size = content_size.filter(|_| FRAME_CONTENT_SIZE_FLAG);
    let single_segment = frame_header_single_segment(params, content_size);
    let fcs_size = content_size.map_or(0, |size| {
        frame_content_size_field_size(size, single_segment)
    });
    ZSTD_FRAMEIDSIZE + 1 + usize::from(!single_segment) + dict_id_field_size(dict_id) + fcs_size
}

/// Writes the frame header and returns its size.
fn write_frame_header(
    dst: &mut [u8],
    params: &Parameters,
    content_size: Option<u64>,
    dict_id: u32,
) -> Result<usize> {
    let content_size = content_size.filter(|_| FRAME_CONTENT_SIZE_FLAG);
    let single_segment = frame_header_single_segment(params, content_size);
    let needed = encoded_frame_header_size(params, content_size, dict_id);
    if dst.len() < ZSTD_FRAMEHEADERSIZE_MAX {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    if dst.len() < needed {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    let mut op = 0usize;
    write_le32(&mut dst[op..], ZSTD_MAGICNUMBER)?;
    op += ZSTD_FRAMEIDSIZE;

    let dict_id_size_code = dict_id_size_code(dict_id);
    let fcs_code = content_size.map_or(0, frame_content_size_code);
    let descriptor = dict_id_size_code
        | (fcs_code << 6)
        | if single_segment { 1 << 5 } else { 0 }
        | (u8::from(params.checksum) << 2);
    dst[op] = descriptor;
    op += 1;

    if !single_segment {
        dst[op] = frame_window_descriptor(params);
        op += 1;
    }

    op += write_dict_id(&mut dst[op..], dict_id, dict_id_size_code)?;

    if let Some(size) = content_size {
        op += write_frame_content_size(&mut dst[op..], size, single_segment)?;
    }
    debug_assert_eq!(op, needed);
    Ok(op)
}

/// Returns whether the header omits the window size.
fn frame_header_single_segment(params: &Parameters, content_size: Option<u64>) -> bool {
    content_size.is_some_and(|size| frame_window_size(params) >= size)
}

/// Returns the window size that the header declares.
fn frame_window_size(params: &Parameters) -> u64 {
    if params.c_params.window_log >= u64::BITS {
        u64::MAX
    } else {
        1u64 << params.c_params.window_log
    }
}

/// Returns the window byte of the header.
fn frame_window_descriptor(params: &Parameters) -> u8 {
    let window_log = params.c_params.window_log.max(ZSTD_WINDOWLOG_ABSOLUTEMIN);
    ((window_log - ZSTD_WINDOWLOG_ABSOLUTEMIN) << 3) as u8
}

/// Returns the header code of the size of a dictionary ID.
fn dict_id_size_code(dict_id: u32) -> u8 {
    u8::from(FRAME_DICT_ID_FLAG && dict_id > 0)
        + u8::from(FRAME_DICT_ID_FLAG && dict_id >= 256)
        + u8::from(FRAME_DICT_ID_FLAG && dict_id >= 65_536)
}

/// Returns the size of a dictionary ID in the header.
fn dict_id_field_size(dict_id: u32) -> usize {
    match dict_id_size_code(dict_id) {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => unreachable!(),
    }
}

/// Writes the dictionary ID and returns its size.
fn write_dict_id(dst: &mut [u8], dict_id: u32, dict_id_size_code: u8) -> Result<usize> {
    match dict_id_size_code {
        0 => Ok(0),
        1 => {
            dst[0] = dict_id as u8;
            Ok(1)
        }
        2 => {
            write_le16(dst, dict_id as u16)?;
            Ok(2)
        }
        3 => {
            write_le32(dst, dict_id)?;
            Ok(4)
        }
        _ => unreachable!(),
    }
}

/// Returns the header code of the size of the content size.
fn frame_content_size_code(size: u64) -> u8 {
    u8::from(size >= 256) + u8::from(size >= 65_536 + 256) + u8::from(size >= 0xFFFF_FFFF)
}

/// Returns the size of the content size in the header.
fn frame_content_size_field_size(size: u64, single_segment: bool) -> usize {
    match frame_content_size_code(size) {
        0 => {
            if single_segment {
                1
            } else {
                0
            }
        }
        1 => 2,
        2 => 4,
        3 => 8,
        _ => unreachable!(),
    }
}

/// Writes the content size and returns the size of its field.
fn write_frame_content_size(dst: &mut [u8], size: u64, single_segment: bool) -> Result<usize> {
    match frame_content_size_code(size) {
        0 if single_segment => {
            dst[0] = size as u8;
            Ok(1)
        }
        0 => Ok(0),
        1 => {
            write_le16(dst, (size - 256) as u16)?;
            Ok(2)
        }
        2 => {
            write_le32(dst, size as u32)?;
            Ok(4)
        }
        3 => {
            write_le64(dst, size)?;
            Ok(8)
        }
        _ => unreachable!(),
    }
}

/// Returns the size of raw blocks for all of the content.
fn raw_blocks_bound(src_size: usize, block_size: usize) -> Result<usize> {
    if src_size == 0 {
        return Ok(ZSTD_BLOCKHEADERSIZE);
    }
    let nb_blocks = src_size.div_ceil(block_size);
    src_size
        .checked_add(
            nb_blocks
                .checked_mul(ZSTD_BLOCKHEADERSIZE)
                .ok_or(ErrorCode::DstSizeTooSmall)?,
        )
        .ok_or(ErrorCode::DstSizeTooSmall)
}

/// Writes all blocks of a frame.
#[allow(clippy::too_many_arguments)]
fn write_frame_blocks_compressing(
    dst: &mut [u8],
    src: &[u8],
    dict: &[u8],
    params: &Parameters,
    dict_entropy: Option<&DictionaryEntropy>,
    prepared_cdict: Option<&PreparedCDict<'_>>,
    workspace: &mut [u8],
) -> Result<usize> {
    let block_size_max = block_size_max(params);
    if src.is_empty() {
        write_block_header(dst, true, 0, 0)?;
        return Ok(ZSTD_BLOCKHEADERSIZE);
    }

    let mut workspace_c_params = params.c_params;
    if let Some(cdict) = prepared_cdict
        && cdict.loaded_dict_end != 0
    {
        let required_window_log = usize::BITS - (cdict.loaded_dict_end - 1).leading_zeros();
        workspace_c_params.window_log = workspace_c_params.window_log.max(required_window_log);
    }

    let mut workspace =
        workspace::EncoderWorkspace::new(workspace, &workspace_c_params, src.len(), dict.len())?;
    workspace.scratch.hash_table.fill(0);
    workspace.scratch.tag_table.fill(0);

    let attach_prepared_dict_match_state = prepared_cdict
        .is_some_and(|cdict| should_attach_prepared_dict_match_state(cdict, src.len()));
    let (prefix_len, mut next_to_update) = if let Some(cdict) = prepared_cdict {
        if attach_prepared_dict_match_state {
            load_prepared_dictionary_content(cdict, src, &mut workspace)?;
            (cdict.loaded_dict_end, cdict.loaded_dict_end)
        } else {
            load_prepared_dictionary_history(cdict, src, &mut workspace)?;
            (
                cdict.loaded_dict_end,
                if cdict.loaded_dict_end == 0 {
                    0
                } else {
                    cdict.next_to_update
                },
            )
        }
    } else {
        (
            prepare_dictionary_history(dict, src, params, &mut workspace)?,
            0,
        )
    };
    let mut window = if attach_prepared_dict_match_state {
        CompressionWindow::new_dict_match_state(prefix_len)
    } else {
        CompressionWindow::new(prefix_len)
    };
    let dict_match_state = if attach_prepared_dict_match_state {
        prepared_cdict.map(|cdict| {
            fast::DictMatchState::new(
                cdict.c_params,
                cdict.hash_table,
                cdict.tag_table,
                0,
                cdict.loaded_dict_end,
            )
        })
    } else {
        None
    };

    if prefix_len != 0 && prepared_cdict.is_none() {
        let mut match_state = fast::MatchState::new(
            params.c_params,
            &mut workspace.scratch.hash_table[..],
            &mut workspace.scratch.tag_table[..],
        );
        match_state.set_window_limits(window.loaded_dict_end, window.low_limit, window.dict_limit);
        fast::fill_row_match_table(
            &mut match_state,
            &workspace.history[..prefix_len + src.len()],
            prefix_len,
        )?;
        next_to_update = prefix_len;
    }

    let mut block_state = BlockState::new(dict_entropy)?;
    let mut op = 0usize;
    let mut ip = 0usize;
    let mut savings = 0i64;
    let mut base_origin = 0usize;

    while ip < src.len() {
        let block_size = presplit::block_size(
            &src[ip..],
            block_size_max,
            savings,
            &mut workspace.scratch.presplit_workspace[..],
        )?;
        let is_first_block = ip == 0;
        let last_block = ip + block_size == src.len();
        let block = &src[ip..ip + block_size];
        let full_base = if prefix_len == 0 {
            src
        } else {
            &workspace.history[..prefix_len + src.len()]
        };
        let full_block_start = prefix_len.checked_add(ip).ok_or(ErrorCode::SrcSizeWrong)?;
        let full_block_end = full_block_start
            .checked_add(block_size)
            .ok_or(ErrorCode::SrcSizeWrong)?;
        let mut block_start = full_block_start
            .checked_sub(base_origin)
            .ok_or(ErrorCode::SrcSizeWrong)?;
        let mut block_end = full_block_end
            .checked_sub(base_origin)
            .ok_or(ErrorCode::SrcSizeWrong)?;

        if window.needs_overflow_correction(block_end) {
            let correction = window.correct_overflow(&params.c_params, block_start)?;
            let correction_usize = correction as usize;
            reduce_match_state_indices(params, &mut workspace.scratch, correction);
            next_to_update = next_to_update.saturating_sub(correction_usize);
            base_origin = base_origin
                .checked_add(correction_usize)
                .ok_or(ErrorCode::SrcSizeWrong)?;
            block_start = block_start
                .checked_sub(correction_usize)
                .ok_or(ErrorCode::SrcSizeWrong)?;
            block_end = block_end
                .checked_sub(correction_usize)
                .ok_or(ErrorCode::SrcSizeWrong)?;
        }

        window.check_dict_validity(block_end, params.c_params.window_log);
        window.enforce_max_distance(block_start, params.c_params.window_log);
        if next_to_update < window.low_limit {
            next_to_update = window.low_limit;
        }
        let base = full_base
            .get(base_origin..)
            .ok_or(ErrorCode::SrcSizeWrong)?;

        let is_rle =
            block_size >= MIN_COMPRESSIBLE_BLOCK_SIZE && literals::all_bytes_identical(block);
        let emitted_size = if is_first_block && is_rle {
            let c_size = compressed_rle_literals_block_size(block_size)?;
            write_block_header(&mut dst[op..], last_block, 2, c_size as u32)?;
            op += ZSTD_BLOCKHEADERSIZE;
            op += write_compressed_rle_literals_block(&mut dst[op..], block)?;
            block_state.invalidate_offset_repeat_if_valid();
            ZSTD_BLOCKHEADERSIZE + c_size
        } else if !is_first_block && literals::all_bytes_identical(block) {
            write_block_header(&mut dst[op..], last_block, 1, block_size as u32)?;
            op += ZSTD_BLOCKHEADERSIZE;
            dst[op] = block[0];
            op += 1;
            block_state.invalidate_offset_repeat_if_valid();
            ZSTD_BLOCKHEADERSIZE + 1
        } else {
            let compressed = compress_block_fast(CompressBlockInput {
                dst: &mut dst[op..],
                src: base,
                block_start,
                block_size,
                params,
                workspace: &mut workspace.scratch,
                window,
                dict_match_state,
                block_state: &mut block_state,
                next_to_update: &mut next_to_update,
            })?;
            match compressed {
                CompressedBlockResult::NotCompressed => {
                    block_state.invalidate_offset_repeat_if_valid();
                    write_block_header(&mut dst[op..], last_block, 0, block_size as u32)?;
                    op += ZSTD_BLOCKHEADERSIZE;
                    dst[op..op + block_size].copy_from_slice(block);
                    op += block_size;
                    ZSTD_BLOCKHEADERSIZE + block_size
                }
                CompressedBlockResult::Body(c_size) => {
                    write_block_header(&mut dst[op..], last_block, 2, c_size as u32)?;
                    op += ZSTD_BLOCKHEADERSIZE + c_size;
                    ZSTD_BLOCKHEADERSIZE + c_size
                }
            }
        };

        savings += block_size as i64 - emitted_size as i64;
        ip += block_size;
    }

    Ok(op)
}

/// Subtracts `correction` from the positions in the tables.
fn reduce_match_state_indices(
    params: &Parameters,
    workspace: &mut workspace::EncoderScratch<'_>,
    correction: u32,
) {
    let mut match_state = fast::MatchState::new(
        params.c_params,
        &mut workspace.hash_table[..],
        &mut workspace.tag_table[..],
    );
    match_state.reduce_indices(correction);
}

/// Copies the dictionary and the input in one buffer and returns the size of the dictionary.
fn prepare_dictionary_history(
    dict: &[u8],
    src: &[u8],
    params: &Parameters,
    workspace: &mut workspace::EncoderWorkspace<'_>,
) -> Result<usize> {
    let prefix_len = workspace::dictionary_prefix_len(&params.c_params, dict.len())?;
    if prefix_len == 0 {
        return Ok(0);
    }
    let needed = prefix_len
        .checked_add(src.len())
        .ok_or(ErrorCode::WorkSpaceTooSmall)?;
    if workspace.history.len() < needed || needed > u32::MAX as usize {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }

    let dict_start = dict.len() - prefix_len;
    workspace.history[..prefix_len].copy_from_slice(&dict[dict_start..]);
    workspace.history[prefix_len..needed].copy_from_slice(src);
    Ok(prefix_len)
}

/// Copies the tables, the content of the dictionary and the input to the workspace.
fn load_prepared_dictionary_history(
    cdict: &PreparedCDict<'_>,
    src: &[u8],
    workspace: &mut workspace::EncoderWorkspace<'_>,
) -> Result<()> {
    let prefix_len = cdict.loaded_dict_end;
    if prefix_len == 0 {
        return Ok(());
    }
    if workspace.scratch.hash_table.len() != cdict.hash_table.len()
        || workspace.scratch.tag_table.len() != cdict.tag_table.len()
    {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }

    let needed = prefix_len
        .checked_add(src.len())
        .ok_or(ErrorCode::WorkSpaceTooSmall)?;
    if workspace.history.len() < needed || cdict.history.len() < prefix_len {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }

    workspace
        .scratch
        .hash_table
        .copy_from_slice(cdict.hash_table);
    workspace.scratch.tag_table.copy_from_slice(cdict.tag_table);
    workspace.history[..prefix_len].copy_from_slice(&cdict.history[..prefix_len]);
    workspace.history[prefix_len..needed].copy_from_slice(src);
    Ok(())
}

/// Copies the content of the dictionary and the input to the workspace.
fn load_prepared_dictionary_content(
    cdict: &PreparedCDict<'_>,
    src: &[u8],
    workspace: &mut workspace::EncoderWorkspace<'_>,
) -> Result<()> {
    let prefix_len = cdict.loaded_dict_end;
    if prefix_len == 0 {
        return Ok(());
    }

    let needed = prefix_len
        .checked_add(src.len())
        .ok_or(ErrorCode::WorkSpaceTooSmall)?;
    if workspace.history.len() < needed || cdict.history.len() < prefix_len {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }

    workspace.history[..prefix_len].copy_from_slice(&cdict.history[..prefix_len]);
    workspace.history[prefix_len..needed].copy_from_slice(src);
    Ok(())
}

/// Returns whether a search in the tables of the dictionary is cheaper than their copy.
fn should_attach_prepared_dict_match_state(
    cdict: &PreparedCDict<'_>,
    pledged_src_size: usize,
) -> bool {
    if cdict.loaded_dict_end == 0 {
        return false;
    }

    /// Largest input size that attaches the tables.
    const ROW_MATCH_ATTACH_DICT_SIZE_CUTOFF: usize = 32 * 1024;
    pledged_src_size <= ROW_MATCH_ATTACH_DICT_SIZE_CUTOFF
}

/// Fills match finder tables with the content of a dictionary.
fn prepare_cdict_tables<'a>(
    dict: &'a [u8],
    params: &Parameters,
    workspace: &'a mut [u8],
) -> Result<PreparedCDict<'a>> {
    let prepared_c_params = params.c_params;
    if dict.is_empty() {
        return Ok(PreparedCDict {
            c_params: prepared_c_params,
            hash_table: &[],
            tag_table: &[],
            history: &[],
            loaded_dict_end: 0,
            next_to_update: 0,
        });
    }

    let prepared =
        workspace::PreparedDictionaryWorkspace::new(workspace, &prepared_c_params, dict.len())?;
    let hash_table = prepared.hash_table;
    let tag_table = prepared.tag_table;
    let history = prepared.history;

    hash_table.fill(0);
    tag_table.fill(0);
    let prefix_len = history.len();
    if prefix_len == 0 {
        return Ok(PreparedCDict {
            c_params: prepared_c_params,
            hash_table,
            tag_table,
            history,
            loaded_dict_end: 0,
            next_to_update: 0,
        });
    }

    let dict_start = dict.len() - prefix_len;
    history.copy_from_slice(&dict[dict_start..]);

    let next_to_update = {
        let mut match_state =
            fast::MatchState::new(prepared_c_params, &mut *hash_table, &mut *tag_table);
        match_state.set_loaded_dict_end(prefix_len);
        fast::fill_row_match_table(&mut match_state, history, prefix_len)?;
        prefix_len
    };

    Ok(PreparedCDict {
        c_params: prepared_c_params,
        hash_table,
        tag_table,
        history,
        loaded_dict_end: prefix_len,
        next_to_update,
    })
}

/// Result of the attempt to compress a block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompressedBlockResult {
    NotCompressed,
    Body(usize),
}

/// Arguments of the compression of one block.
struct CompressBlockInput<'a, 'scratch, 'dict> {
    dst: &'a mut [u8],
    src: &'a [u8],
    block_start: usize,
    block_size: usize,
    params: &'a Parameters,
    workspace: &'a mut workspace::EncoderScratch<'scratch>,
    window: CompressionWindow,
    dict_match_state: Option<fast::DictMatchState<'dict>>,
    block_state: &'a mut BlockState,
    next_to_update: &'a mut usize,
}

/// Compresses one block without its header.
fn compress_block_fast(input: CompressBlockInput<'_, '_, '_>) -> Result<CompressedBlockResult> {
    let CompressBlockInput {
        dst,
        src,
        block_start,
        block_size,
        params,
        workspace,
        window,
        dict_match_state,
        block_state,
        next_to_update,
    } = input;
    if dst.len() < ZSTD_BLOCKHEADERSIZE {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    if block_size < MIN_COMPRESSIBLE_BLOCK_SIZE {
        return Ok(CompressedBlockResult::NotCompressed);
    }

    let mut seq_store = seq::SeqStore::new_with_literals(
        &mut workspace.sequences[..],
        &mut workspace.ll_code[..],
        &mut workspace.ml_code[..],
        &mut workspace.of_code[..],
        &mut workspace.literals[..block_size],
    )?;
    let mut candidate_rep = block_state.prev_cblock.rep;
    let mut match_state = fast::MatchState::new(
        params.c_params,
        &mut workspace.hash_table[..],
        &mut workspace.tag_table[..],
    );
    match_state.set_window_limits(window.loaded_dict_end, window.low_limit, window.dict_limit);
    match_state.next_to_update = *next_to_update;
    let use_dict_match_state = dict_match_state.is_some()
        && window.loaded_dict_end != 0
        && window.low_limit == window.dict_limit;
    let last_literals = if use_dict_match_state {
        fast::compress_block_lazy2_dict_match_state(
            &mut match_state,
            dict_match_state.expect("dict-match-state checked above"),
            &mut seq_store,
            &mut candidate_rep,
            src,
            block_start,
            block_size,
        )?
    } else if window.has_ext_dict() {
        fast::compress_block_lazy2_ext_dict(
            &mut match_state,
            &mut seq_store,
            &mut candidate_rep,
            src,
            block_start,
            block_size,
        )?
    } else {
        fast::compress_block_lazy2_no_dict(
            &mut match_state,
            &mut seq_store,
            &mut candidate_rep,
            src,
            block_start,
            block_size,
        )?
    };
    *next_to_update = match_state.next_to_update;
    let last_literals_start = block_start + block_size - last_literals;
    seq_store.store_last_literals(&src[last_literals_start..block_start + block_size])?;

    block_state.stage_next_cblock_repcodes(candidate_rep);

    let entropy_result = entropy_compress_seq_store(
        &mut dst[ZSTD_BLOCKHEADERSIZE..],
        &mut seq_store,
        &block_state.prev_cblock.entropy,
        &mut block_state.next_cblock.entropy,
        &mut workspace.count_workspace[..],
        &mut workspace.hist_workspace[..],
    );
    let c_size = match entropy_result {
        Ok(0) | Err(ErrorCode::DstSizeTooSmall) => {
            return Ok(CompressedBlockResult::NotCompressed);
        }
        Ok(c_size) => c_size,
        Err(error) => return Err(error),
    };

    let min_gain = literals::min_gain(block_size);
    if min_gain >= block_size || c_size >= block_size - min_gain {
        return Ok(CompressedBlockResult::NotCompressed);
    }

    block_state.confirm_repcodes_and_entropy_tables();
    block_state.invalidate_offset_repeat_if_valid();
    Ok(CompressedBlockResult::Body(c_size))
}

/// Writes the literals section and the sequences section, or returns 0 for a raw block.
#[allow(clippy::too_many_arguments)]
fn entropy_compress_seq_store(
    dst: &mut [u8],
    seq_store: &mut seq::SeqStore<'_>,
    prev_entropy: &EntropyCTables,
    next_entropy: &mut EntropyCTables,
    count_workspace: &mut [u32],
    hist_workspace: &mut [u32],
) -> Result<usize> {
    let nb_seq = seq_store.nb_seq;
    let lit_size = seq_store.literals().len();
    let suspect_uncompressible =
        nb_seq == 0 || lit_size / nb_seq >= SUSPECT_UNCOMPRESSIBLE_LITERAL_RATIO;
    let mut op = literals::compress_literals(
        dst,
        seq_store.literals(),
        &prev_entropy.huf,
        &mut next_entropy.huf,
        false,
        suspect_uncompressible,
        count_workspace,
        hist_workspace,
    )?;
    let seq_size = seq::encode_sequence_section(
        &mut dst[op..],
        seq_store,
        &prev_entropy.fse,
        &mut next_entropy.fse,
        count_workspace,
        hist_workspace,
    )?;
    if seq_size == 0 {
        return Ok(0);
    }
    op += seq_size;
    Ok(op)
}

/// Returns the size of a compressed block with one repeated byte.
fn compressed_rle_literals_block_size(regenerated_size: usize) -> Result<usize> {
    literals::literal_header_size(regenerated_size)?
        .checked_add(2)
        .ok_or(ErrorCode::DstSizeTooSmall)
}

/// Writes a compressed block with one repeated byte and no sequences.
fn write_compressed_rle_literals_block(dst: &mut [u8], src: &[u8]) -> Result<usize> {
    let needed = compressed_rle_literals_block_size(src.len())?;
    if dst.len() < needed {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    let mut op = literals::compress_rle_literals_block(dst, src)?;
    dst[op] = 0;
    op += 1;
    Ok(op)
}

/// Writes a block header.
fn write_block_header(
    dst: &mut [u8],
    last_block: bool,
    block_type: u32,
    block_size: u32,
) -> Result<()> {
    if dst.len() < ZSTD_BLOCKHEADERSIZE || block_size > 0x1F_FFFF {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    let header = u32::from(last_block) | (block_type << 1) | (block_size << 3);
    dst[0] = header as u8;
    dst[1] = (header >> 8) as u8;
    dst[2] = (header >> 16) as u8;
    Ok(())
}

/// Encoding tables of the literals and of the sequences.
#[derive(Clone, Debug)]
struct EntropyCTables {
    fse: seq::FseCTables,
    huf: huf::CTables,
}

impl EntropyCTables {
    /// Returns the predefined tables.
    fn new_default() -> Result<Self> {
        Ok(Self {
            fse: seq::FseCTables::new_default()?,
            huf: huf::CTables::new(),
        })
    }
}

/// State that the next block can reuse.
#[derive(Clone, Debug)]
struct CompressedBlockState {
    entropy: EntropyCTables,
    rep: [u32; seq::ZSTD_REP_NUM],
}

impl CompressedBlockState {
    /// Returns the state at the start of a frame.
    fn new_default() -> Result<Self> {
        Ok(Self {
            entropy: EntropyCTables::new_default()?,
            rep: seq::REP_START_VALUE,
        })
    }

    /// Returns the state that a full dictionary defines.
    fn from_dictionary(entropy: &DictionaryEntropy) -> Self {
        Self {
            entropy: EntropyCTables {
                fse: entropy.fse.clone(),
                huf: entropy.huf.clone(),
            },
            rep: entropy.rep,
        }
    }

    /// Requires a check before the offset table is reused.
    fn invalidate_offset_repeat_if_valid(&mut self) {
        self.entropy.fse.invalidate_offset_repeat_if_valid();
    }
}

/// State before and after the current block.
#[derive(Clone, Debug)]
struct BlockState {
    prev_cblock: CompressedBlockState,
    next_cblock: CompressedBlockState,
}

impl BlockState {
    /// Returns the state at the start of a frame.
    fn new(dict_entropy: Option<&DictionaryEntropy>) -> Result<Self> {
        let prev_cblock = if let Some(entropy) = dict_entropy {
            CompressedBlockState::from_dictionary(entropy)
        } else {
            CompressedBlockState::new_default()?
        };
        Ok(Self {
            next_cblock: prev_cblock.clone(),
            prev_cblock,
        })
    }

    /// Accepts the state after a compressed block.
    fn confirm_repcodes_and_entropy_tables(&mut self) {
        swap(&mut self.prev_cblock, &mut self.next_cblock);
    }

    /// Prepares the state after the current block with the repeated offsets `rep`.
    fn stage_next_cblock_repcodes(&mut self, rep: [u32; seq::ZSTD_REP_NUM]) {
        self.next_cblock = self.prev_cblock.clone();
        self.next_cblock.rep = rep;
    }

    /// Requires a check before the offset table is reused.
    fn invalidate_offset_repeat_if_valid(&mut self) {
        self.prev_cblock.invalidate_offset_repeat_if_valid();
    }
}

/// Tables and repeated offsets of a full dictionary.
#[derive(Clone, Debug)]
struct DictionaryEntropy {
    fse: seq::FseCTables,
    huf: huf::CTables,
    rep: [u32; seq::ZSTD_REP_NUM],
}

/// A parsed dictionary.
#[derive(Clone, Debug)]
struct LoadedDictionary<'dict> {
    content: &'dict [u8],
    dict_id: u32,
    entropy: Option<DictionaryEntropy>,
}

/// Parses a raw or full dictionary.
fn load_dictionary_for_compression(dict: &[u8]) -> Result<LoadedDictionary<'_>> {
    if dict.len() < 8 {
        return Ok(LoadedDictionary {
            content: dict,
            dict_id: 0,
            entropy: None,
        });
    }
    let magic = read_le32(dict).map_err(|_| ErrorCode::DictionaryCorrupted)?;
    if magic != ZSTD_MAGIC_DICTIONARY {
        return Ok(LoadedDictionary {
            content: dict,
            dict_id: 0,
            entropy: None,
        });
    }
    if dict.len() <= 8 {
        return Err(ErrorCode::DictionaryCorrupted);
    }

    let dict_id =
        read_le32(&dict[ZSTD_FRAMEIDSIZE..]).map_err(|_| ErrorCode::DictionaryCorrupted)?;
    let (entropy, content_offset) = load_full_dictionary_entropy(dict)?;
    Ok(LoadedDictionary {
        content: &dict[content_offset..],
        dict_id,
        entropy: Some(entropy),
    })
}

/// Reads the tables and offsets and returns the position of the dictionary content.
fn load_full_dictionary_entropy(dict: &[u8]) -> Result<(DictionaryEntropy, usize)> {
    let mut ip = 8usize;

    let (huf, huf_size) = huf::CTables::from_dictionary(&dict[ip..])?;
    ip = ip
        .checked_add(huf_size)
        .ok_or(ErrorCode::DictionaryCorrupted)?;
    if ip > dict.len() {
        return Err(ErrorCode::DictionaryCorrupted);
    }

    let (fse, rep, seq_size) = seq::FseCTables::from_dictionary(&dict[ip..])?;
    ip = ip
        .checked_add(seq_size)
        .ok_or(ErrorCode::DictionaryCorrupted)?;
    if ip > dict.len() {
        return Err(ErrorCode::DictionaryCorrupted);
    }

    Ok((DictionaryEntropy { fse, huf, rep }, ip))
}

/// Returns the position of `content`, which ends `dict`.
fn dictionary_content_offset(dict: &[u8], content: &[u8]) -> usize {
    dict.len() - content.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_state_stages_repcodes_confirms_and_invalidates_offset_repeat() {
        let mut block_state = BlockState::new(None).unwrap();
        block_state.prev_cblock.entropy.fse.offset_bits_repeat_mode = seq::FseRepeat::Valid;
        block_state.stage_next_cblock_repcodes([9, 8, 7]);
        block_state.next_cblock.entropy.fse.lit_length_repeat_mode = seq::FseRepeat::Check;

        assert_eq!(block_state.prev_cblock.rep, seq::REP_START_VALUE);
        assert_eq!(
            block_state.prev_cblock.entropy.fse.offset_bits_repeat_mode,
            seq::FseRepeat::Valid
        );

        block_state.confirm_repcodes_and_entropy_tables();

        assert_eq!(block_state.prev_cblock.rep, [9, 8, 7]);
        assert_eq!(
            block_state.prev_cblock.entropy.fse.lit_length_repeat_mode,
            seq::FseRepeat::Check
        );
        assert_eq!(
            block_state.prev_cblock.entropy.fse.offset_bits_repeat_mode,
            seq::FseRepeat::Valid
        );
        assert_eq!(block_state.next_cblock.rep, seq::REP_START_VALUE);

        block_state.invalidate_offset_repeat_if_valid();

        assert_eq!(
            block_state.prev_cblock.entropy.fse.offset_bits_repeat_mode,
            seq::FseRepeat::Check
        );
    }

    #[test]
    fn compression_window_invalidates_dictionary_at_block_end_but_enforces_from_block_start() {
        let mut window = CompressionWindow::new(1024);

        window.check_dict_validity(2049, 10);
        window.enforce_max_distance(2048, 10);

        assert_eq!(window.loaded_dict_end, 0);
        assert_eq!(window.low_limit, 1024);
        assert_eq!(window.dict_limit, 1024);
    }

    #[test]
    fn compression_window_overflow_correction_rebases_indices_and_preserves_cycle() {
        let mut c_params = CompressionParameters::for_level(1, 0, 0);
        c_params.window_log = 20;
        c_params.chain_log = 10;
        let cycle_mask = (1usize << cycle_log(c_params.chain_log)) - 1;
        let current = ZSTD_CURRENT_MAX + 1234;
        let mut window = CompressionWindow {
            low_limit: current - (1 << 19),
            dict_limit: current - (1 << 18),
            loaded_dict_end: current - (1 << 18),
            nb_overflow_corrections: 0,
        };

        assert!(window.needs_overflow_correction(current + 1));
        let correction = window.correct_overflow(&c_params, current).unwrap() as usize;
        let corrected_current = current - correction;

        assert!(correction > 0);
        assert_eq!(current & cycle_mask, corrected_current & cycle_mask);
        assert!(corrected_current >= window_size(c_params.window_log));
        assert!(corrected_current - window_size(c_params.window_log) >= ZSTD_WINDOW_START_INDEX);
        assert_eq!(window.loaded_dict_end, 0);
        assert_eq!(window.nb_overflow_corrections, 1);
        assert!(window.low_limit <= corrected_current);
        assert!(window.dict_limit <= corrected_current);
    }

    #[test]
    fn frame_start_cparams_include_direct_dictionary_size() {
        let dict = [0u8; 20 * 1024];
        let options = EncodeOptions {
            level: 1,
            ..EncodeOptions::DEFAULT
        };
        let requested =
            parameters_for_options(options, 32, dict.len(), CParamMode::NoAttach).unwrap();

        let params = requested.applied_for_frame(
            32,
            ActiveDictionary {
                content: &dict,
                size: dict.len(),
                dict_id: 0,
                entropy: None,
                prepared: None,
            },
        );
        let expected = requested.resolved_c_params(32, dict.len(), CParamMode::NoAttach);
        let no_dict_params = parameters_for_options(options, 32, 0, CParamMode::NoAttach).unwrap();
        let no_dict = no_dict_params.resolved_c_params(32, 0, CParamMode::NoAttach);

        assert_eq!(params.c_params, expected);
        assert_ne!(params.c_params, no_dict);
    }

    #[test]
    fn frame_start_cparams_use_attach_mode_for_small_prepared_dictionary_frames() {
        let dict = [0u8; 40 * 1024];
        let options = EncodeOptions {
            level: 1,
            ..EncodeOptions::DEFAULT
        };
        let requested =
            parameters_for_options(options, 1024, dict.len(), CParamMode::NoAttach).unwrap();
        let prepared_params = parameters_for_options(
            options,
            ZSTD_CONTENTSIZE_UNKNOWN,
            dict.len(),
            CParamMode::Create,
        )
        .unwrap();
        let prepared = PreparedCDict {
            c_params: prepared_params.c_params,
            hash_table: &[],
            tag_table: &[],
            history: &[],
            loaded_dict_end: dict.len(),
            next_to_update: dict.len(),
        };

        let params = requested.applied_for_frame(
            1024,
            ActiveDictionary {
                content: &dict,
                size: dict.len(),
                dict_id: 0,
                entropy: None,
                prepared: Some(&prepared),
            },
        );
        let mut expected =
            adjust_cparams_internal(prepared.c_params, 1024, dict.len(), CParamMode::Attach);
        expected.window_log = requested
            .resolved_c_params(1024, dict.len(), CParamMode::Attach)
            .window_log;
        let no_attach = requested.resolved_c_params(1024, dict.len(), CParamMode::NoAttach);

        assert_eq!(params.c_params, expected);
        assert_ne!(params.c_params, no_attach);
    }

    #[test]
    fn frame_header_encodes_dictionary_id_size_codes() {
        let mut params = Parameters::default();
        params.c_params.window_log = ZSTD_WINDOWLOG_ABSOLUTEMIN;

        for (dict_id, code, field_size) in [
            (0, 0, 0),
            (1, 1, 1),
            (255, 1, 1),
            (256, 2, 2),
            (65_535, 2, 2),
            (65_536, 3, 4),
            (u32::MAX, 3, 4),
        ] {
            let mut dst = [0u8; ZSTD_FRAMEHEADERSIZE_MAX];

            let written = write_frame_header(&mut dst, &params, None, dict_id).unwrap();

            assert_eq!(written, 6 + field_size, "dict_id={dict_id}");
            assert_eq!(dst[4] & 3, code, "dict_id={dict_id}");
        }
    }

    fn assert_frame_header_bytes(
        params: &Parameters,
        content_size: Option<u64>,
        dict_id: u32,
        expected: &[u8],
    ) {
        let mut dst = [0u8; ZSTD_FRAMEHEADERSIZE_MAX];

        let written = write_frame_header(&mut dst, params, content_size, dict_id).unwrap();

        assert_eq!(
            encoded_frame_header_size(params, content_size, dict_id),
            expected.len()
        );
        assert_eq!(written, expected.len());
        assert_eq!(&dst[..written], expected);
    }

    #[test]
    fn frame_header_matches_reference_matrix_for_standard_dicts_and_sizes() {
        let mut params = Parameters::default();
        params.c_params.window_log = ZSTD_WINDOWLOG_MAX;
        let window_log_byte = ((ZSTD_WINDOWLOG_MAX - ZSTD_WINDOWLOG_ABSOLUTEMIN) << 3) as u8;

        assert_frame_header_bytes(&params, Some(0), 0, &[0x28, 0xB5, 0x2F, 0xFD, 0x20, 0x00]);
        assert_frame_header_bytes(
            &params,
            Some(256),
            255,
            &[0x28, 0xB5, 0x2F, 0xFD, 0x61, 0xFF, 0x00, 0x00],
        );
        assert_frame_header_bytes(
            &params,
            Some(65_536 + 256),
            0,
            &[0x28, 0xB5, 0x2F, 0xFD, 0xA0, 0x00, 0x01, 0x01, 0x00],
        );
        assert_frame_header_bytes(
            &params,
            Some(0xC000_0000),
            0,
            &[
                0x28,
                0xB5,
                0x2F,
                0xFD,
                0x80,
                window_log_byte,
                0x00,
                0x00,
                0x00,
                0xC0,
            ],
        );
        assert_frame_header_bytes(
            &params,
            Some(0xFFFF_FFFF),
            0,
            &[
                0x28,
                0xB5,
                0x2F,
                0xFD,
                0xC0,
                window_log_byte,
                0xFF,
                0xFF,
                0xFF,
                0xFF,
                0x00,
                0x00,
                0x00,
                0x00,
            ],
        );
    }

    #[test]
    fn frame_content_size_code_matches_reference_boundaries() {
        assert_eq!(frame_content_size_code(255), 0);
        assert_eq!(frame_content_size_code(256), 1);
        assert_eq!(frame_content_size_code(65_535 + 256), 1);
        assert_eq!(frame_content_size_code(65_536 + 256), 2);
        assert_eq!(frame_content_size_code(0xFFFF_FFFE), 2);
        assert_eq!(frame_content_size_code(0xFFFF_FFFF), 3);
    }
}
