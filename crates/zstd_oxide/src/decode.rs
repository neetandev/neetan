//! Decoder of Zstandard frames.

mod bitstream;
mod block;
mod context;
mod dict;
mod frame_decoder;
pub(crate) mod fse;
pub(crate) mod huf;
mod literals;
pub(crate) mod seq;
mod seq_tables;
mod sequence_exec;
mod sequence_state;
mod sequences;

use context::DContext;
pub use context::DecodeDictionary;
use frame_decoder::Dictionary;

use crate::frame::ZSTD_BLOCKSIZE_MAX;

/// Number of bytes behind the end of a copy that the copy can read and write.
pub(crate) const WILDCOPY_OVERLENGTH: usize = 32;
/// Number of bytes that a copy step handles at once.
pub(crate) const WILDCOPY_VECLEN: usize = 16;

/// Errors of the encoder and the decoder with the numbers of the Zstandard library.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum ErrorCode {
    /// An operation failed without a more specific reason.
    Generic = 1,
    /// The input does not start with a frame.
    PrefixUnknown = 10,
    /// The frame header uses a reserved bit.
    FrameParameterUnsupported = 14,
    /// The window of the frame exceeds the limit of the decoder.
    FrameParameterWindowTooLarge = 16,
    /// The input is damaged.
    CorruptionDetected = 20,
    /// The checksum does not match the output.
    ChecksumWrong = 22,
    /// The header of a literals section is damaged.
    LiteralsHeaderWrong = 24,
    /// The dictionary is damaged.
    DictionaryCorrupted = 30,
    /// The frame needs another dictionary.
    DictionaryWrong = 32,
    /// The combination of the parameters is not supported.
    ParameterCombinationUnsupported = 41,
    /// A parameter is out of range.
    ParameterOutOfBound = 42,
    /// The table log of an entropy table exceeds the maximum.
    TableLogTooLarge = 44,
    /// A symbol exceeds the maximum.
    MaxSymbolValueTooLarge = 46,
    /// The largest allowed symbol is too small for the data.
    MaxSymbolValueTooSmall = 48,
    /// The workspace is too small.
    WorkSpaceTooSmall = 66,
    /// The output is too small.
    DstSizeTooSmall = 70,
    /// The input is too short or too long.
    SrcSizeWrong = 72,
}

impl core::fmt::Display for ErrorCode {
    /// Writes a short description of the error.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::Generic => "Zstandard operation failed",
            Self::PrefixUnknown => "input does not start with a Zstandard frame",
            Self::FrameParameterUnsupported => "unsupported frame header",
            Self::FrameParameterWindowTooLarge => "frame window exceeds the limit",
            Self::CorruptionDetected => "invalid Zstandard data",
            Self::ChecksumWrong => "content checksum mismatch",
            Self::LiteralsHeaderWrong => "invalid literals header",
            Self::DictionaryCorrupted => "invalid dictionary",
            Self::DictionaryWrong => "frame needs another dictionary",
            Self::ParameterCombinationUnsupported => "unsupported combination of parameters",
            Self::ParameterOutOfBound => "parameter out of range",
            Self::TableLogTooLarge => "entropy table too large",
            Self::MaxSymbolValueTooLarge => "symbol exceeds the maximum",
            Self::MaxSymbolValueTooSmall => "largest allowed symbol too small",
            Self::WorkSpaceTooSmall => "workspace too small",
            Self::DstSizeTooSmall => "output too small",
            Self::SrcSizeWrong => "wrong input size",
        })
    }
}

impl core::error::Error for ErrorCode {}

/// Result of an operation of this crate.
pub type Result<T> = core::result::Result<T, ErrorCode>;

/// Type of frame described by a frame header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameType {
    /// Standard Zstandard frame.
    Zstd,
    /// Skippable Zstandard frame.
    Skippable,
}

/// Options for one-shot decompression.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeOptions {
    /// Maximum accepted frame window size in bytes.
    pub max_window_size: usize,
}

impl DecodeOptions {
    /// Default decompression options.
    pub const DEFAULT: Self = Self {
        max_window_size: 1 << 27,
    };
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Parsed Zstandard frame header metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    /// Declared decompressed content size, or `u64::MAX` for an unknown size.
    pub frame_content_size: u64,
    /// Required history window size for the frame.
    pub window_size: u64,
    /// Maximum decompressed block size for the frame.
    pub block_size_max: u32,
    /// Frame type.
    pub frame_type: FrameType,
    /// Encoded frame header size in bytes.
    pub header_size: u32,
    /// Dictionary id declared by the frame.
    pub dict_id: u32,
    /// Whether the frame carries a content checksum.
    pub checksum_flag: bool,
}

/// Sizes of a decompressed frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodedFrame {
    /// Number of bytes that the frame has in the source, with its header and its checksum.
    pub read: usize,
    /// Number of bytes that the frame has in the output.
    pub written: usize,
}

/// Returns the minimum workspace size that decompresses every frame.
pub const fn decompress_workspace_bound() -> usize {
    ZSTD_BLOCKSIZE_MAX
}

/// Decompresses all frames of `src` into `dst` and returns the number of written bytes.
///
/// `src` holds any number of complete frames without other data between or behind them. Skippable
/// frames produce no output. An empty `src` gives an empty output.
pub fn decompress(dst: &mut [u8], src: &[u8], workspace: &mut [u8]) -> Result<usize> {
    decompress_with_options(dst, src, DecodeOptions::DEFAULT, workspace)
}

/// Decompresses all frames of `src` into `dst` with explicit options.
pub fn decompress_with_options(
    dst: &mut [u8],
    src: &[u8],
    options: DecodeOptions,
    workspace: &mut [u8],
) -> Result<usize> {
    decompress_using_dict(dst, src, &[], options, workspace)
}

/// Decompresses the frame at the start of `src` into `dst`.
///
/// The result tells the size of the frame in `src`. Data behind the frame is not read and causes no
/// error. A skippable frame gives `ErrorCode::PrefixUnknown`.
pub fn decompress_frame(
    dst: &mut [u8],
    src: &[u8],
    options: DecodeOptions,
    workspace: &mut [u8],
) -> Result<DecodedFrame> {
    let mut dctx = DContext::new(options);
    let dict = Dictionary::Unprepared(&[]);
    frame_decoder::decompress_frame(&mut dctx, dst, src, dict, workspace)
}

/// Decompresses all frames of `src` into `dst` with the raw or full dictionary `dict`.
pub fn decompress_using_dict(
    dst: &mut [u8],
    src: &[u8],
    dict: &[u8],
    options: DecodeOptions,
    workspace: &mut [u8],
) -> Result<usize> {
    let mut dctx = DContext::new(options);
    let dict = Dictionary::Unprepared(dict);
    frame_decoder::decompress_frames(&mut dctx, dst, src, dict, workspace)
}

/// Decompresses all frames of `src` into `dst` with a prepared dictionary.
pub fn decompress_using_prepared_dict(
    dst: &mut [u8],
    src: &[u8],
    dict: &DecodeDictionary<'_>,
    options: DecodeOptions,
    workspace: &mut [u8],
) -> Result<usize> {
    let mut dctx = DContext::new(options);
    let dict = Dictionary::Prepared(dict);
    frame_decoder::decompress_frames(&mut dctx, dst, src, dict, workspace)
}

/// Parses the header of a standard or skippable frame.
pub fn frame_header(src: &[u8]) -> Result<FrameHeader> {
    frame_decoder::get_frame_header_advanced(src)
}

/// Returns the decompressed size that a standard frame declares in its header.
pub fn frame_content_size(src: &[u8]) -> Result<Option<u64>> {
    frame_decoder::frame_content_size(src)
}
