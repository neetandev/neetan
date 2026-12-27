//! A safe, portable encoder and decoder for raw LZMA streams and the lzip file format.
//!
//! The raw streams have no header and use the fixed properties `lc=3`, `lp=0`, and `pb=2`.
//! A stream ends in one of two ways:
//!
//! - With an end marker. This is the LZMA-302eos format of the
//!   [LZIP specification](https://datatracker.ietf.org/doc/draft-diaz-lzip/).
//! - After the last symbol. The decoder must know the size of the output.
//!
//! [`compress_lzip`] writes a whole lzip file. [`decompress_lzip_with_limit`] reads one and verifies
//! its checksums.
//!
//! # Example
//!
//! ```
//! use lzma::{DecodeStatus, EndMarker, LzmaDecoder, LzmaEncoder, StreamEnd};
//!
//! let input = b"LZMA-302eos";
//! let mut compressed = [0; 64];
//! let mut output = [0; 11];
//!
//! let length = LzmaEncoder::new(4096, EndMarker::Written)?.encode(input, &mut compressed)?;
//! let mut decoder = LzmaDecoder::new(4096, StreamEnd::Marker)?;
//! let progress = decoder.decode(&compressed[..length], &mut output, true)?;
//! assert_eq!(progress.status, DecodeStatus::Finished);
//! assert_eq!(&output, input);
//!
//! let length = LzmaEncoder::new(4096, EndMarker::Omitted)?.encode(input, &mut compressed)?;
//! decoder.reset(StreamEnd::OutputSize(input.len() as u64));
//! let progress = decoder.decode(&compressed[..length], &mut output, true)?;
//! assert_eq!(progress.status, DecodeStatus::Finished);
//! assert_eq!(progress.input_consumed, length);
//! assert_eq!(&output, input);
//! # Ok::<(), lzma::Error>(())
//! ```
//!
//! # Credits
//!
//! A port of the 7-Zip code that Igor Pavlov released into the public domain.
//!
//! # License
//!
//! This crate is available under the 0BSD license.

#![warn(missing_docs)]
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
extern crate std;

#[cfg(test)]
#[path = "../tests/common.rs"]
mod test_data;

mod crc32;
mod decoder;
mod encoder;
mod lzip;
mod match_finder;
pub use decoder::LzmaDecoder;
pub use encoder::LzmaEncoder;
pub use lzip::{LzipError, compress_lzip, decompress_lzip_with_limit};

/// The end marker of an encoded stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndMarker {
    /// An end marker follows the last symbol.
    Written,
    /// The stream ends after the last symbol.
    Omitted,
}

/// The end of a stream that a decoder expects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamEnd {
    /// An end marker follows the last symbol.
    Marker,
    /// The stream has no end marker and decodes to this number of bytes.
    OutputSize(u64),
}

/// The result of a decoder call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeProgress {
    /// The number of input bytes accepted by this call.
    pub input_consumed: usize,
    /// The number of output bytes written by this call.
    pub output_written: usize,
    /// The resource needed next, or stream completion.
    pub status: DecodeStatus,
}

/// The decoder state after a successful call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeStatus {
    /// Supply more input bytes.
    NeedsInput,
    /// Supply more output space.
    NeedsOutput,
    /// The decoder checked the end of the stream and the final range code.
    ///
    /// For [`StreamEnd::OutputSize`], compare the consumed input with the length of the stream to
    /// detect damaged data that reaches this state early.
    Finished,
}

/// The cause of a codec error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// The dictionary size is outside the supported range.
    InvalidDictionarySize,
    /// Working memory cannot be allocated or its size cannot be represented.
    AllocationFailed,
    /// The input contains an invalid coding sequence.
    InvalidData,
    /// The final input ends before the stream is complete.
    TruncatedInput,
    /// The encoder needs a larger output slice.
    OutputTooSmall,
    /// Reset the decoder after an earlier error.
    InvalidState,
}

/// A codec error with byte counts for the current call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error {
    /// The cause of the error.
    pub kind: ErrorKind,
    /// The number of input bytes accepted before the error.
    pub input_consumed: usize,
    /// The number of output bytes written before the error.
    pub output_written: usize,
}

impl Error {
    /// Create an error before input or output processing.
    fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            input_consumed: 0,
            output_written: 0,
        }
    }
}

impl core::fmt::Display for Error {
    /// Describe the error without allocating memory.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self.kind {
            ErrorKind::InvalidDictionarySize => {
                "dictionary size must be between 4096 and 536870912 bytes"
            }
            ErrorKind::AllocationFailed => "cannot allocate working memory",
            ErrorKind::InvalidData => "invalid LZMA data",
            ErrorKind::TruncatedInput => "input ends before the end of the stream",
            ErrorKind::OutputTooSmall => "output slice is too small",
            ErrorKind::InvalidState => "reset the decoder after an error",
        })
    }
}

impl core::error::Error for Error {}

/// Check a dictionary size before allocation.
fn dictionary_length(dictionary_size: u32) -> Result<usize, Error> {
    if !(4096..=536_870_912).contains(&dictionary_size) {
        return Err(Error::new(ErrorKind::InvalidDictionarySize));
    }
    usize::try_from(dictionary_size).map_err(|_| Error::new(ErrorKind::AllocationFailed))
}

/// Allocate initialized storage without an allocation panic.
fn allocate<T: Clone>(length: usize, value: T) -> Result<alloc::vec::Vec<T>, Error> {
    let mut storage = alloc::vec::Vec::new();
    storage
        .try_reserve_exact(length)
        .map_err(|_| Error::new(ErrorKind::AllocationFailed))?;
    storage.resize(length, value);
    Ok(storage)
}
