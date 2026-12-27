//! Reader and writer of lzip files.
//!
//! A file holds one or more members. A member has a header with the size of the dictionary, an LZMA
//! stream with an end marker, and a trailer with the checksum, the size of the data and the size of
//! the member.

use alloc::{vec, vec::Vec};
use core::{error::Error, fmt};

use crate::{
    DecodeStatus, EndMarker, ErrorKind, LzmaDecoder, LzmaEncoder, StreamEnd, crc32::crc32,
};

/// Magic bytes at the start of a member.
const MAGIC: [u8; 4] = *b"LZIP";

/// The version of the format.
const VERSION: u8 = 1;

/// Size of the header: the magic bytes, the version and the coded dictionary size.
const HEADER_SIZE: usize = 6;

/// Size of the trailer: the checksum, the size of the data and the size of the member.
const TRAILER_SIZE: usize = 20;

/// Base 2 logarithm of the smallest dictionary.
const MINIMUM_DICTIONARY_LOG: u8 = 12;

/// Base 2 logarithm of the largest dictionary.
const MAXIMUM_DICTIONARY_LOG: u8 = 29;

/// Number of bytes by which the output grows while a member decodes.
const OUTPUT_STEP: usize = 1 << 20;

/// Cause of a failed read or write of an lzip file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LzipError {
    /// The file ends inside of a member.
    Truncated,
    /// A member does not start with the magic bytes.
    InvalidMagic,
    /// A member has an unknown version.
    UnsupportedVersion(u8),
    /// The coded dictionary size of a member is out of range.
    InvalidDictionarySize(u8),
    /// The LZMA stream of a member is damaged, or the memory for the codec is missing.
    Lzma(ErrorKind),
    /// The checksum of the data is wrong.
    ChecksumMismatch,
    /// The size of the data or the size of the member is wrong.
    LengthMismatch,
    /// The data exceeds the size limit.
    TooLarge,
}

impl fmt::Display for LzipError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("the lzip file is truncated"),
            Self::InvalidMagic => formatter.write_str("the data has no lzip header"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "the lzip version {version} is unsupported")
            }
            Self::InvalidDictionarySize(coded) => {
                write!(
                    formatter,
                    "the lzip dictionary size {coded:#04X} is invalid"
                )
            }
            Self::Lzma(kind) => write!(formatter, "the lzip data has an LZMA error: {kind:?}"),
            Self::ChecksumMismatch => formatter.write_str("the lzip checksum is wrong"),
            Self::LengthMismatch => formatter.write_str("the lzip length is wrong"),
            Self::TooLarge => formatter.write_str("the lzip data is too large"),
        }
    }
}

impl Error for LzipError {}

/// Compresses `input` into an lzip file with one member.
pub fn compress_lzip(input: &[u8]) -> Result<Vec<u8>, LzipError> {
    let dictionary_log = (input.len().max(1).next_power_of_two().ilog2() as u8)
        .clamp(MINIMUM_DICTIONARY_LOG, MAXIMUM_DICTIONARY_LOG);
    let mut encoder = LzmaEncoder::new(1 << dictionary_log, EndMarker::Written)
        .map_err(|error| LzipError::Lzma(error.kind))?;
    let mut stream = vec![0; input.len() + input.len() / 8 + 1024];
    let length = loop {
        match encoder.encode(input, &mut stream) {
            Ok(length) => break length,
            Err(error) if error.kind == ErrorKind::OutputTooSmall => {
                let doubled = stream.len() * 2;
                stream.resize(doubled, 0);
            }
            Err(error) => return Err(LzipError::Lzma(error.kind)),
        }
    };

    let member_size = HEADER_SIZE + length + TRAILER_SIZE;
    let mut file = Vec::with_capacity(member_size);
    file.extend_from_slice(&MAGIC);
    file.extend_from_slice(&[VERSION, dictionary_log]);
    file.extend_from_slice(&stream[..length]);
    file.extend_from_slice(&crc32(input).to_le_bytes());
    file.extend_from_slice(&(input.len() as u64).to_le_bytes());
    file.extend_from_slice(&(member_size as u64).to_le_bytes());
    Ok(file)
}

/// Decompresses an lzip file and checks the checksum and the sizes of each member.
///
/// The result joins the data of all members. Data of more than `limit` bytes and bytes after the
/// last member are errors.
pub fn decompress_lzip_with_limit(input: &[u8], limit: usize) -> Result<Vec<u8>, LzipError> {
    let mut output = Vec::new();
    let mut rest = input;
    loop {
        rest = decompress_member(rest, &mut output, limit)?;
        if rest.is_empty() {
            return Ok(output);
        }
    }
}

/// Appends the data of the first member of `input` to `output` and returns the input after the
/// member.
fn decompress_member<'a>(
    input: &'a [u8],
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<&'a [u8], LzipError> {
    // A dictionary of the size limit covers the data of every accepted member.
    let largest_dictionary = u32::try_from(limit)
        .unwrap_or(u32::MAX)
        .max(1 << MINIMUM_DICTIONARY_LOG);
    let dictionary_size = read_header(input)?.min(largest_dictionary);
    let data = &input[HEADER_SIZE..];
    let mut decoder = LzmaDecoder::new(dictionary_size, StreamEnd::Marker)
        .map_err(|error| LzipError::Lzma(error.kind))?;
    let start = output.len();
    let mut consumed = 0;
    loop {
        let position = output.len();
        output.resize(position + OUTPUT_STEP, 0);
        let progress = decoder
            .decode(&data[consumed..], &mut output[position..], true)
            .map_err(|error| match error.kind {
                ErrorKind::TruncatedInput => LzipError::Truncated,
                kind => LzipError::Lzma(kind),
            })?;
        consumed += progress.input_consumed;
        output.truncate(position + progress.output_written);
        if output.len() > limit {
            return Err(LzipError::TooLarge);
        }
        match progress.status {
            DecodeStatus::Finished => break,
            DecodeStatus::NeedsOutput => {}
            DecodeStatus::NeedsInput => return Err(LzipError::Truncated),
        }
    }

    let (trailer, rest) = data[consumed..]
        .split_first_chunk::<TRAILER_SIZE>()
        .ok_or(LzipError::Truncated)?;
    let member = &output[start..];
    if trailer[..4] != crc32(member).to_le_bytes() {
        return Err(LzipError::ChecksumMismatch);
    }
    let member_size = HEADER_SIZE + consumed + TRAILER_SIZE;
    if trailer[4..12] != (member.len() as u64).to_le_bytes()
        || trailer[12..] != (member_size as u64).to_le_bytes()
    {
        return Err(LzipError::LengthMismatch);
    }
    Ok(rest)
}

/// Checks the header of a member and returns the size of its dictionary.
///
/// The low 5 bits of the coded size hold the base 2 logarithm of a base size. The high 3 bits hold
/// the number of sixteenths that are subtracted from the base size.
fn read_header(input: &[u8]) -> Result<u32, LzipError> {
    let header = input
        .first_chunk::<HEADER_SIZE>()
        .ok_or(LzipError::Truncated)?;
    if header[..4] != MAGIC {
        return Err(LzipError::InvalidMagic);
    }
    let (version, coded) = (header[4], header[5]);
    if version != VERSION {
        return Err(LzipError::UnsupportedVersion(version));
    }
    let base_log = coded & 0x1F;
    if !(MINIMUM_DICTIONARY_LOG..=MAXIMUM_DICTIONARY_LOG).contains(&base_log) {
        return Err(LzipError::InvalidDictionarySize(coded));
    }
    let base = 1u32 << base_log;
    let size = base - base / 16 * u32::from(coded >> 5);
    if size < 1 << MINIMUM_DICTIONARY_LOG {
        return Err(LzipError::InvalidDictionarySize(coded));
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Size limit of the tests.
    const LIMIT: usize = 1 << 22;

    /// A member of another encoder with the data `track 1 track 2 track 3`.
    const FIRST_MEMBER: &[u8] = &[
        0x4C, 0x5A, 0x49, 0x50, 0x01, 0x0C, 0x00, 0x3A, 0x1C, 0x88, 0x45, 0xB8, 0x5A, 0xA5, 0xDE,
        0xA1, 0xD7, 0x7D, 0xE2, 0x8F, 0x4B, 0x15, 0x4D, 0x17, 0xFF, 0xFE, 0xDD, 0x80, 0x00, 0x32,
        0x02, 0x94, 0x8B, 0x17, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x31, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
    ];

    /// A member of another encoder with the data ` track 4`.
    const SECOND_MEMBER: &[u8] = &[
        0x4C, 0x5A, 0x49, 0x50, 0x01, 0x0C, 0x00, 0x10, 0x1D, 0x0A, 0x46, 0x22, 0xF7, 0x2F, 0xE6,
        0xB3, 0x02, 0xB9, 0x95, 0xFF, 0xFF, 0x91, 0xE4, 0x00, 0x00, 0x0B, 0x17, 0xEA, 0xBF, 0x08,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2D, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn members_of_another_encoder_are_joined() {
        assert_eq!(
            decompress_lzip_with_limit(FIRST_MEMBER, LIMIT).as_deref(),
            Ok(&b"track 1 track 2 track 3"[..])
        );
        let file = [FIRST_MEMBER, SECOND_MEMBER].concat();
        assert_eq!(
            decompress_lzip_with_limit(&file, LIMIT).as_deref(),
            Ok(&b"track 1 track 2 track 3 track 4"[..])
        );
    }

    #[test]
    fn every_truncated_file_is_an_error() {
        for length in 0..FIRST_MEMBER.len() {
            assert_eq!(
                decompress_lzip_with_limit(&FIRST_MEMBER[..length], LIMIT),
                Err(LzipError::Truncated),
                "{length} bytes"
            );
        }
    }

    #[test]
    fn damaged_fields_are_errors() {
        let trailer = FIRST_MEMBER.len() - TRAILER_SIZE;
        for (offset, value, expected) in [
            (0, 0, LzipError::InvalidMagic),
            (4, 0, LzipError::UnsupportedVersion(0)),
            (5, 11, LzipError::InvalidDictionarySize(11)),
            (5, 30, LzipError::InvalidDictionarySize(30)),
            (5, 0x2C, LzipError::InvalidDictionarySize(0x2C)),
            (trailer, 0, LzipError::ChecksumMismatch),
            (trailer + 4, 0, LzipError::LengthMismatch),
            (trailer + 12, 0, LzipError::LengthMismatch),
        ] {
            let mut file = FIRST_MEMBER.to_vec();
            file[offset] = value;
            assert_eq!(
                decompress_lzip_with_limit(&file, LIMIT),
                Err(expected),
                "offset {offset}"
            );
        }
        let trailing = [FIRST_MEMBER, b"trailing"].concat();
        assert_eq!(
            decompress_lzip_with_limit(&trailing, LIMIT),
            Err(LzipError::InvalidMagic)
        );
    }

    #[test]
    fn the_dictionary_covers_the_data() {
        for (size, coded) in [(0, 12), (4096, 12), (4097, 13), (1_261_568, 21)] {
            assert_eq!(
                compress_lzip(&vec![0; size]).unwrap()[5],
                coded,
                "{size} bytes"
            );
        }
    }

    #[test]
    fn data_above_the_limit_is_an_error() {
        let file = compress_lzip(&vec![0; 5000]).unwrap();
        assert_eq!(
            decompress_lzip_with_limit(&file, 5000).map(|data| data.len()),
            Ok(5000)
        );
        assert_eq!(
            decompress_lzip_with_limit(&file, 4999),
            Err(LzipError::TooLarge)
        );

        let file = compress_lzip(b"track").unwrap();
        assert_eq!(
            decompress_lzip_with_limit(&file, 5).as_deref(),
            Ok(&b"track"[..])
        );
        assert_eq!(
            decompress_lzip_with_limit(&file, 4),
            Err(LzipError::TooLarge)
        );
        assert_eq!(
            decompress_lzip_with_limit(&file, usize::MAX).as_deref(),
            Ok(&b"track"[..])
        );
    }
}
