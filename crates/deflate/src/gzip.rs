//! Reader and writer of gzip files (RFC 1952).

use alloc::{vec, vec::Vec};
use core::fmt;

use crate::{DecodeError, Decoder, Encoder, crc32, maximum_encoded_length};

/// Magic bytes at the start of a member.
const MAGIC: [u8; 2] = [0x1F, 0x8B];

/// Compression method of Deflate, the only defined method.
const METHOD_DEFLATE: u8 = 8;

/// Header flag of a header checksum.
const FLAG_HEADER_CHECKSUM: u8 = 1 << 1;

/// Header flag of an extra field.
const FLAG_EXTRA: u8 = 1 << 2;

/// Header flag of a file name.
const FLAG_NAME: u8 = 1 << 3;

/// Header flag of a comment.
const FLAG_COMMENT: u8 = 1 << 4;

/// Reserved header flags, which must be zero.
const RESERVED_FLAGS: u8 = 0xE0;

/// Size of the header without the optional fields.
const FIXED_HEADER_SIZE: usize = 10;

/// Header of a written member: no optional fields, no time and an unknown operating system.
const WRITTEN_HEADER: [u8; FIXED_HEADER_SIZE] =
    [MAGIC[0], MAGIC[1], METHOD_DEFLATE, 0, 0, 0, 0, 0, 0, 0xFF];

/// Size of the checksum and the length after the data of a member.
const TRAILER_SIZE: usize = 8;

/// Largest ratio of decompressed to compressed size that Deflate reaches.
const MAXIMUM_EXPANSION: usize = 1032;

/// Ratio of decompressed to compressed size up to which the length field of the file gives the
/// first size of the output buffer.
const FIRST_EXPANSION: usize = 64;

/// Smallest size of the output buffer after it grew.
const MINIMUM_SIZE: usize = 4096;

/// Cause of a failed read of a gzip file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GzipError {
    /// The file ends inside of the header or the trailer of a member.
    Truncated,
    /// A member does not start with the magic bytes.
    InvalidMagic,
    /// A member has a compression method other than Deflate.
    UnsupportedMethod(u8),
    /// A member has reserved header flags set.
    ReservedFlags(u8),
    /// The checksum of a header is wrong.
    HeaderChecksumMismatch,
    /// The compressed data of a member is invalid.
    Deflate(DecodeError),
    /// The checksum of the decompressed data is wrong.
    ChecksumMismatch {
        /// Checksum in the file.
        stored: u32,
        /// Checksum of the decompressed data.
        computed: u32,
    },
    /// The length of the decompressed data is wrong.
    LengthMismatch {
        /// Length in the file.
        stored: u32,
        /// Length of the decompressed data, modulo 2^32.
        computed: u32,
    },
    /// The decompressed data exceeds the size limit.
    TooLarge,
}

impl fmt::Display for GzipError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("the gzip file is truncated"),
            Self::InvalidMagic => formatter.write_str("the data has no gzip header"),
            Self::UnsupportedMethod(method) => {
                write!(
                    formatter,
                    "the gzip compression method {method} is unsupported"
                )
            }
            Self::ReservedFlags(flags) => {
                write!(
                    formatter,
                    "the gzip header flags {flags:#04X} hold reserved bits"
                )
            }
            Self::HeaderChecksumMismatch => {
                formatter.write_str("the checksum of the gzip header is wrong")
            }
            Self::Deflate(error) => error.fmt(formatter),
            Self::ChecksumMismatch { stored, computed } => write!(
                formatter,
                "the gzip checksum is {stored:08X}, the data has {computed:08X}"
            ),
            Self::LengthMismatch { stored, computed } => write!(
                formatter,
                "the gzip length is {stored}, the data has {computed} bytes"
            ),
            Self::TooLarge => formatter.write_str("the gzip data is too large"),
        }
    }
}

impl core::error::Error for GzipError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Deflate(error) => Some(error),
            Self::Truncated
            | Self::InvalidMagic
            | Self::UnsupportedMethod(_)
            | Self::ReservedFlags(_)
            | Self::HeaderChecksumMismatch
            | Self::ChecksumMismatch { .. }
            | Self::LengthMismatch { .. }
            | Self::TooLarge => None,
        }
    }
}

impl From<DecodeError> for GzipError {
    fn from(error: DecodeError) -> Self {
        Self::Deflate(error)
    }
}

/// Compresses `input` into a gzip file with one member.
///
/// The same input always gives the same file.
pub fn compress_gzip(input: &[u8]) -> Vec<u8> {
    let stream_bound = maximum_encoded_length(input.len());
    let mut file = vec![0; FIXED_HEADER_SIZE + stream_bound + TRAILER_SIZE];
    file[..FIXED_HEADER_SIZE].copy_from_slice(&WRITTEN_HEADER);
    let length = Encoder::new()
        .encode(input, &mut file[FIXED_HEADER_SIZE..])
        .expect("the output has space for the largest stream");
    file.truncate(FIXED_HEADER_SIZE + length);
    file.extend_from_slice(&crc32(input).to_le_bytes());
    file.extend_from_slice(&(input.len() as u32).to_le_bytes());
    file
}

/// Decompresses a gzip file and checks the checksum and the length of each member.
///
/// The result joins the data of all members. Data after the last member is an error.
pub fn decompress_gzip(input: &[u8]) -> Result<Vec<u8>, GzipError> {
    decompress_gzip_with_limit(input, usize::MAX)
}

/// Decompresses a gzip file like [`decompress_gzip`]. Data of more than `limit` bytes is an error,
/// and the output buffer never exceeds `limit` bytes.
pub fn decompress_gzip_with_limit(input: &[u8], limit: usize) -> Result<Vec<u8>, GzipError> {
    read_header(input)?;
    // The length field at the end of the file belongs to the last member. It is a good first
    // size for a file with one member. The buffer doubles when it is too small.
    let size = input
        .last_chunk::<4>()
        .map_or(0, |field| u32::from_le_bytes(*field) as usize)
        .min(input.len().saturating_mul(FIRST_EXPANSION))
        .min(limit);
    let mut output = vec![0; size];
    let mut decoder = Decoder::new();
    let mut produced = 0;
    let mut rest = input;
    loop {
        rest = decompress_member(&mut decoder, rest, &mut output, &mut produced, limit)?;
        if rest.is_empty() {
            output.truncate(produced);
            return Ok(output);
        }
    }
}

/// Decompresses the first member of `input` and returns the input after the member.
///
/// `output` is a buffer whose first `produced` bytes hold the data so far. It grows when the
/// data of the member does not fit, up to `limit` bytes.
fn decompress_member<'a>(
    decoder: &mut Decoder,
    input: &'a [u8],
    output: &mut Vec<u8>,
    produced: &mut usize,
    limit: usize,
) -> Result<&'a [u8], GzipError> {
    let data = &input[read_header(input)?..];
    let start = *produced;
    let largest_size = data.len().saturating_mul(MAXIMUM_EXPANSION);
    let lengths = loop {
        match decoder.decode(data, &mut output[start..]) {
            Err(DecodeError::OutputTooSmall) if output.len() - start < largest_size => {
                if output.len() >= limit {
                    return Err(GzipError::TooLarge);
                }
                let doubled = output.len().saturating_mul(2).max(MINIMUM_SIZE);
                let largest = start.saturating_add(largest_size).min(limit);
                output.resize(doubled.min(largest), 0);
            }
            result => break result?,
        }
    };
    *produced = start + lengths.produced;

    let (checksum, rest) = data[lengths.consumed..]
        .split_first_chunk::<4>()
        .ok_or(GzipError::Truncated)?;
    let (length, rest) = rest.split_first_chunk::<4>().ok_or(GzipError::Truncated)?;
    let stored = u32::from_le_bytes(*checksum);
    let computed = crc32(&output[start..*produced]);
    if stored != computed {
        return Err(GzipError::ChecksumMismatch { stored, computed });
    }
    let stored = u32::from_le_bytes(*length);
    let computed = lengths.produced as u32;
    if stored != computed {
        return Err(GzipError::LengthMismatch { stored, computed });
    }
    Ok(rest)
}

/// Checks the header of a member and returns its size.
fn read_header(input: &[u8]) -> Result<usize, GzipError> {
    let magic = input.first_chunk::<2>().ok_or(GzipError::Truncated)?;
    if *magic != MAGIC {
        return Err(GzipError::InvalidMagic);
    }
    let header = input
        .first_chunk::<FIXED_HEADER_SIZE>()
        .ok_or(GzipError::Truncated)?;
    let (method, flags) = (header[2], header[3]);
    if method != METHOD_DEFLATE {
        return Err(GzipError::UnsupportedMethod(method));
    }
    if flags & RESERVED_FLAGS != 0 {
        return Err(GzipError::ReservedFlags(flags));
    }

    let mut position = FIXED_HEADER_SIZE;
    if flags & FLAG_EXTRA != 0 {
        let length = read_u16(input, position)?;
        position += 2 + usize::from(length);
    }
    for flag in [FLAG_NAME, FLAG_COMMENT] {
        if flags & flag != 0 {
            let text = input.get(position..).ok_or(GzipError::Truncated)?;
            let length = text.iter().position(|&byte| byte == 0);
            position += length.ok_or(GzipError::Truncated)? + 1;
        }
    }
    let header = input.get(..position).ok_or(GzipError::Truncated)?;
    if flags & FLAG_HEADER_CHECKSUM != 0 {
        if read_u16(input, position)? != crc32(header) as u16 {
            return Err(GzipError::HeaderChecksumMismatch);
        }
        position += 2;
    }
    Ok(position)
}

/// Reads a little endian 16 bit value.
fn read_u16(input: &[u8], position: usize) -> Result<u16, GzipError> {
    input
        .get(position..)
        .and_then(|rest| rest.first_chunk::<2>())
        .map(|bytes| u16::from_le_bytes(*bytes))
        .ok_or(GzipError::Truncated)
}

#[cfg(test)]
mod tests {
    use core::error::Error;

    use test_support::allocation::count_allocated_bytes;

    use super::*;
    use crate::test_data::Random;

    /// Data of the test member.
    const DATA: &[u8] = b"track 1 track 2 track 3";

    /// `DATA` as a raw Deflate stream.
    const STREAM: &[u8] = &[
        0x2B, 0x29, 0x4A, 0x4C, 0xCE, 0x56, 0x30, 0x54, 0x28, 0x01, 0xD3, 0x46, 0x50, 0xDA, 0x18,
        0x00,
    ];

    /// Header without optional fields.
    const PLAIN_HEADER: &[u8] = &[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0xFF];

    /// Returns a gzip member with the given header, checksum and length.
    fn member_with_trailer(header: &[u8], checksum: u32, length: u32) -> Vec<u8> {
        [
            header,
            STREAM,
            &checksum.to_le_bytes(),
            &length.to_le_bytes(),
        ]
        .concat()
    }

    /// Returns a valid gzip member with the given header.
    fn member(header: &[u8]) -> Vec<u8> {
        member_with_trailer(header, crc32(DATA), DATA.len() as u32)
    }

    /// Returns a header with the optional fields that `flags` selects.
    fn header(flags: u8) -> Vec<u8> {
        let mut header = PLAIN_HEADER.to_vec();
        header[3] = flags;
        if flags & FLAG_EXTRA != 0 {
            header.extend_from_slice(&[5, 0, 0, 1, 2, 3, 4]);
        }
        if flags & FLAG_NAME != 0 {
            header.extend_from_slice(b"name.bin\0");
        }
        if flags & FLAG_COMMENT != 0 {
            header.extend_from_slice(b"\0");
        }
        if flags & FLAG_HEADER_CHECKSUM != 0 {
            let checksum = crc32(&header) as u16;
            header.extend_from_slice(&checksum.to_le_bytes());
        }
        header
    }

    #[test]
    fn a_written_file_holds_one_member() {
        assert!(compress_gzip(DATA).starts_with(PLAIN_HEADER));
        assert_eq!(decompress_gzip(&compress_gzip(DATA)).as_deref(), Ok(DATA));
        let mut random = Random::new(1);
        for data in [
            Vec::new(),
            vec![0; 1_261_568],
            random.bytes(300_000, 256),
            random.bytes(300_000, 4),
        ] {
            assert!(decompress_gzip(&compress_gzip(&data)) == Ok(data));
        }
    }

    #[test]
    fn all_combinations_of_header_fields() {
        // Bit 0 marks a text file and has no field.
        for flags in 0..32 {
            let file = member(&header(flags));
            assert_eq!(decompress_gzip(&file).as_deref(), Ok(DATA), "flags {flags}");
        }
    }

    #[test]
    fn several_members() {
        let empty = [PLAIN_HEADER, &[3, 0], &[0; 8]].concat();
        let file = [
            member(PLAIN_HEADER),
            empty.clone(),
            member(&header(8)),
            empty,
        ]
        .concat();
        assert_eq!(decompress_gzip(&file), Ok(DATA.repeat(2)));
    }

    /// Returns the size of the data of `member_of_zeros`.
    fn zeros_size(matches: usize) -> usize {
        1 + 258 * matches
    }

    /// Returns a member of zero bytes: one fixed block with a literal and with `matches`
    /// matches of the length 258 and the distance 1.
    fn member_of_zeros(matches: usize) -> Vec<u8> {
        let mut file = PLAIN_HEADER.to_vec();
        let (mut buffer, mut count) = (0b011u32, 3);
        let mut push = |code: u32, bits: u32| {
            for bit in (0..bits).rev() {
                buffer |= (code >> bit & 1) << count;
                count += 1;
                if count == 8 {
                    file.push(buffer as u8);
                    buffer = 0;
                    count = 0;
                }
            }
        };
        push(0x30, 8);
        for _ in 0..matches {
            push(0b1100_0101, 8);
            push(0, 5);
        }
        push(0, 7);
        push(0, 7);
        let size = zeros_size(matches);
        file.extend_from_slice(&crc32(&vec![0; size]).to_le_bytes());
        file.extend_from_slice(&(size as u32).to_le_bytes());
        file
    }

    #[test]
    fn output_grows_past_the_length_field_of_the_last_member() {
        let large = member_of_zeros(400);
        let data = vec![0; zeros_size(400)];
        assert!(decompress_gzip(&large).as_ref() == Ok(&data));
        let file = [large, member(PLAIN_HEADER)].concat();
        assert!(decompress_gzip(&file) == Ok([&data, DATA].concat()));
    }

    #[test]
    fn work_is_linear_in_the_number_of_members() {
        // Work on the size of the last member for each small member adds up to terabytes.
        const MEMBERS: usize = 100_000;
        const MATCHES: usize = 125_000;
        let empty = [PLAIN_HEADER, &[3, 0], &[0; 8]].concat();
        for (small, small_data) in [(member(PLAIN_HEADER), DATA), (empty, &[][..])] {
            let file = [small.repeat(MEMBERS), member_of_zeros(MATCHES)].concat();
            let output = decompress_gzip(&file).unwrap();
            let (start, zeros) = output.split_at(MEMBERS * small_data.len());
            assert!(start == small_data.repeat(MEMBERS));
            assert_eq!(zeros.len(), zeros_size(MATCHES));
            assert!(zeros.iter().all(|&byte| byte == 0));
            assert!(output.capacity() <= 2 * output.len());
        }
    }

    #[test]
    fn invalid_headers() {
        let mut file = member(PLAIN_HEADER);
        file[0] = 0;
        assert_eq!(decompress_gzip(&file), Err(GzipError::InvalidMagic));

        let mut file = member(PLAIN_HEADER);
        file[2] = 7;
        assert_eq!(decompress_gzip(&file), Err(GzipError::UnsupportedMethod(7)));

        for flag in [0x20, 0x40, 0x80] {
            let mut file = member(PLAIN_HEADER);
            file[3] = flag;
            assert_eq!(decompress_gzip(&file), Err(GzipError::ReservedFlags(flag)));
        }

        let mut file = member(&header(FLAG_HEADER_CHECKSUM));
        file[4] = 1;
        assert_eq!(
            decompress_gzip(&file),
            Err(GzipError::HeaderChecksumMismatch)
        );
    }

    #[test]
    fn wrong_checksum() {
        let computed = crc32(DATA);
        let file = member_with_trailer(PLAIN_HEADER, 5, DATA.len() as u32);
        let expected = GzipError::ChecksumMismatch {
            stored: 5,
            computed,
        };
        assert_eq!(decompress_gzip(&file), Err(expected));
    }

    #[test]
    fn wrong_length() {
        let computed = DATA.len() as u32;
        for stored in [0, computed - 1, computed + 1, u32::MAX] {
            let file = member_with_trailer(PLAIN_HEADER, crc32(DATA), stored);
            let expected = GzipError::LengthMismatch { stored, computed };
            assert_eq!(decompress_gzip(&file), Err(expected));
        }
    }

    #[test]
    fn cut_file() {
        let file = member(&header(0x1E));
        let data_start = header(0x1E).len();
        for length in 0..file.len() {
            let error = decompress_gzip(&file[..length]).unwrap_err();
            if length < data_start || length >= data_start + STREAM.len() {
                assert_eq!(error, GzipError::Truncated, "{length} bytes");
            } else {
                let expected = GzipError::Deflate(DecodeError::TruncatedInput);
                assert_eq!(error, expected, "{length} bytes");
            }
        }
    }

    #[test]
    fn data_after_the_last_member() {
        let mut file = member(PLAIN_HEADER);
        file.extend_from_slice(&[0; 4]);
        assert_eq!(decompress_gzip(&file), Err(GzipError::InvalidMagic));
    }

    #[test]
    fn messages_and_sources() {
        let error = GzipError::from(DecodeError::DistanceTooFar);
        assert_eq!(error.to_string(), DecodeError::DistanceTooFar.to_string());
        assert!(error.source().is_some());
        let error = GzipError::ReservedFlags(0x20);
        assert_eq!(
            error.to_string(),
            "the gzip header flags 0x20 hold reserved bits"
        );
        assert!(error.source().is_none());
    }

    #[test]
    fn the_limit_bounds_the_data_and_the_memory() {
        let file = member_of_zeros(125_000);
        let size = zeros_size(125_000);
        let whole = decompress_gzip_with_limit(&file, size);
        assert_eq!(whole.map(|data| data.len()), Ok(size));
        let below = decompress_gzip_with_limit(&file, size - 1);
        assert_eq!(below, Err(GzipError::TooLarge));

        let limit = 1 << 20;
        let (allocated, result) =
            count_allocated_bytes(|| decompress_gzip_with_limit(&file, limit));
        assert_eq!(result, Err(GzipError::TooLarge));
        assert!(allocated < 4 * limit, "{allocated} bytes");
    }

    /// Verifies that the length field causes no allocation in front of a wrong header, and that a
    /// valid header limits it by the size of the file.
    #[test]
    fn a_huge_length_field_allocates_little_memory() {
        let mut file = member_with_trailer(PLAIN_HEADER, crc32(DATA), u32::MAX);
        file.splice(PLAIN_HEADER.len().., vec![0xFF; 1 << 16]);
        let (allocated, result) = count_allocated_bytes(|| decompress_gzip(&file));
        assert!(matches!(result, Err(GzipError::Deflate(_))));
        assert!(allocated <= 65 << 16, "{allocated} bytes");

        file[0] = 0;
        let (allocated, result) = count_allocated_bytes(|| decompress_gzip(&file));
        assert_eq!(result, Err(GzipError::InvalidMagic));
        assert_eq!(allocated, 0);
    }
}
