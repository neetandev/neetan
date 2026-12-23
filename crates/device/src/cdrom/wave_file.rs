//! The search for the samples in a RIFF WAVE file.

use std::{iter, ops::Range};

use super::sound_file::{MAXIMUM_SAMPLE_BYTES, SAMPLE_PAIR_SIZE, SampleFormat};

/// Number of bytes of the RIFF header with the file type.
const RIFF_HEADER_LENGTH: usize = 12;

/// Number of bytes of the header of a chunk.
const CHUNK_HEADER_LENGTH: usize = 8;

/// The format tag of PCM samples.
const FORMAT_PCM: u16 = 1;

/// The format tag of a format chunk whose subformat holds the format of the samples.
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// The subformat of PCM samples.
const SUBFORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The place of the subformat in a format chunk.
const SUBFORMAT_RANGE: Range<usize> = 24..40;

/// The samples in a WAVE file.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct WaveSamples {
    /// The place of the complete samples in the file.
    pub(super) range: Range<usize>,
    /// The sign of missing samples.
    pub(super) defect: Option<String>,
}

/// Returns whether a file has the header of a WAVE file.
pub(super) fn is_wave_file(content: &[u8]) -> bool {
    content.starts_with(b"RIFF") && content.get(8..RIFF_HEADER_LENGTH) == Some(b"WAVE")
}

/// A chunk of a WAVE file.
struct Chunk {
    identifier: [u8; 4],
    /// The place of the content in the file.
    start: usize,
    /// The declared number of bytes of the content.
    length: u32,
}

/// Returns the chunks of a WAVE file.
fn chunks(content: &[u8]) -> impl Iterator<Item = Chunk> {
    let mut position = RIFF_HEADER_LENGTH;
    iter::from_fn(move || {
        let header = content
            .get(position..)?
            .first_chunk::<CHUNK_HEADER_LENGTH>()?;
        let [identifier @ .., length0, length1, length2, length3] = *header;
        let chunk = Chunk {
            identifier,
            start: position + CHUNK_HEADER_LENGTH,
            length: u32::from_le_bytes([length0, length1, length2, length3]),
        };
        // A chunk with an odd length has a padding byte.
        let length = chunk.length as usize;
        position = chunk
            .start
            .saturating_add(length)
            .saturating_add(length % 2);
        Some(chunk)
    })
}

/// Finds the samples in a WAVE file. An error describes the problem of the file.
pub(super) fn find_samples(content: &[u8]) -> Result<WaveSamples, String> {
    let mut chunks = chunks(content);
    let mut has_format = false;
    while let Some(chunk) = chunks.next() {
        let available = &content[chunk.start..];
        match &chunk.identifier {
            b"fmt " => {
                available
                    .get(..chunk.length as usize)
                    .and_then(read_format)
                    .ok_or("has an incomplete fmt chunk")??;
                has_format = true;
            }
            b"data" if has_format => {
                if is_streamed_length(chunk.length) {
                    return Ok(measure_samples(
                        chunk.start,
                        available.len(),
                        available.len(),
                    ));
                }
                let mut samples =
                    measure_samples(chunk.start, chunk.length as usize, available.len());
                if chunks.any(|chunk| chunk.identifier == *b"data") {
                    samples
                        .defect
                        .get_or_insert_with(|| "has a second data chunk".to_string());
                }
                return Ok(samples);
            }
            b"data" => return Err("has no fmt chunk in front of the data chunk".to_string()),
            _ => {}
        }
    }
    Err("has no data chunk".to_string())
}

/// Returns whether a data chunk has a length that a program declares when it writes a stream: 0, or
/// a length beyond the longest disc.
fn is_streamed_length(length: u32) -> bool {
    length == 0 || u64::from(length) > MAXIMUM_SAMPLE_BYTES
}

/// Checks the format of the samples in a format chunk. Returns `None` for a chunk that is too short.
fn read_format(chunk: &[u8]) -> Option<Result<(), String>> {
    let field = |offset: usize| {
        let bytes = chunk.get(offset..)?.first_chunk()?;
        Some(u16::from_le_bytes(*bytes))
    };
    let format_tag = field(0)?;
    let sample_rate = u32::from_le_bytes(*chunk.get(4..)?.first_chunk()?);
    let format = SampleFormat {
        sample_rate,
        bits_per_sample: field(14)?,
        channels: field(2)?,
    };
    let is_pcm = match format_tag {
        FORMAT_PCM => true,
        FORMAT_EXTENSIBLE => chunk.get(SUBFORMAT_RANGE)? == SUBFORMAT_PCM,
        _ => false,
    };
    Some(if is_pcm {
        format.check()
    } else {
        Err(format!(
            "has samples of the WAVE format {format_tag:#06X}. Only PCM is supported"
        ))
    })
}

/// Returns the samples of a data chunk with `available` bytes up to the end of the file.
fn measure_samples(start: usize, length: usize, available: usize) -> WaveSamples {
    let present = length.min(available);
    let defect = if present < length {
        Some(format!(
            "declares {length} bytes of samples, but holds only {present} bytes"
        ))
    } else if !present.is_multiple_of(SAMPLE_PAIR_SIZE) {
        Some("ends with an incomplete sample".to_string())
    } else {
        None
    };
    WaveSamples {
        range: start..start + present - present % SAMPLE_PAIR_SIZE,
        defect,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Returns a chunk with its padding byte.
    pub(in super::super) fn chunk(identifier: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let mut chunk = identifier.to_vec();
        chunk.extend((content.len() as u32).to_le_bytes());
        chunk.extend(content);
        chunk.resize(chunk.len().next_multiple_of(2), 0);
        chunk
    }

    /// Returns the content of a format chunk.
    pub(in super::super) fn format_chunk(tag: u16, format: SampleFormat) -> Vec<u8> {
        let block_size = format.channels * format.bits_per_sample.div_ceil(8);
        let mut content = Vec::new();
        content.extend(tag.to_le_bytes());
        content.extend(format.channels.to_le_bytes());
        content.extend(format.sample_rate.to_le_bytes());
        content.extend((format.sample_rate * u32::from(block_size)).to_le_bytes());
        content.extend(block_size.to_le_bytes());
        content.extend(format.bits_per_sample.to_le_bytes());
        content
    }

    /// Returns a WAVE file of the given chunks.
    pub(in super::super) fn riff_file(chunks: &[Vec<u8>]) -> Vec<u8> {
        let chunks = chunks.concat();
        let mut file = b"RIFF".to_vec();
        file.extend((chunks.len() as u32 + 4).to_le_bytes());
        file.extend(b"WAVE");
        file.extend(chunks);
        file
    }

    /// Returns a WAVE file with the samples of a CD.
    pub(in super::super) fn wave_file(samples: &[u8]) -> Vec<u8> {
        riff_file(&[
            chunk(b"fmt ", &format_chunk(FORMAT_PCM, SampleFormat::CD)),
            chunk(b"data", samples),
        ])
    }

    /// Returns a WAVE file whose data chunk declares another length.
    pub(in super::super) fn wave_file_with_length(samples: &[u8], length: u32) -> Vec<u8> {
        let mut file = wave_file(samples);
        file[40..44].copy_from_slice(&length.to_le_bytes());
        file
    }

    /// Returns the samples that the search finds.
    fn samples(file: &[u8]) -> (&[u8], Option<String>) {
        let found = find_samples(file).unwrap();
        (&file[found.range], found.defect)
    }

    #[test]
    fn chunks_around_the_samples_are_skipped() {
        let format = chunk(b"fmt ", &format_chunk(FORMAT_PCM, SampleFormat::CD));
        let file = riff_file(&[
            chunk(b"LIST", b"odd"),
            chunk(b"junk", b""),
            format,
            chunk(b"fact", &[1, 2, 3, 4, 5]),
            chunk(b"data", b"samples."),
            chunk(b"LIST", b"more text"),
        ]);
        assert!(is_wave_file(&file));
        assert_eq!(samples(&file), (b"samples.".as_slice(), None));
    }

    #[test]
    fn the_extensible_format_holds_pcm() {
        let mut format = format_chunk(FORMAT_EXTENSIBLE, SampleFormat::CD);
        format.extend([22, 0, 16, 0, 3, 0, 0, 0]);
        format.extend(SUBFORMAT_PCM);
        let file = |format: &[u8]| riff_file(&[chunk(b"fmt ", format), chunk(b"data", b"1234")]);
        assert_eq!(samples(&file(&format)), (b"1234".as_slice(), None));

        let error = find_samples(&file(&format[..38])).unwrap_err();
        assert_eq!(error, "has an incomplete fmt chunk");
        format[SUBFORMAT_RANGE.start] = 3;
        let error = find_samples(&file(&format)).unwrap_err();
        assert!(error.contains("WAVE format 0xFFFE"), "{error}");
    }

    #[test]
    fn the_present_samples_count() {
        for (length, defect) in [
            (0, None),
            (u32::MAX, None),
            (0x7FFF_F000, None),
            (MAXIMUM_SAMPLE_BYTES as u32 + 1, None),
            (
                9,
                Some("declares 9 bytes of samples, but holds only 8 bytes"),
            ),
            (
                MAXIMUM_SAMPLE_BYTES as u32,
                Some("declares 1058400000 bytes of samples, but holds only 8 bytes"),
            ),
        ] {
            let file = wave_file_with_length(b"samples.", length);
            let expected = (b"samples.".as_slice(), defect.map(str::to_string));
            assert_eq!(samples(&file), expected);
        }
        let expected = Some("ends with an incomplete sample".to_string());
        assert_eq!(
            samples(&wave_file(b"samples")),
            (b"samp".as_slice(), expected)
        );
        assert_eq!(samples(&wave_file(b"")), (b"".as_slice(), None));
    }

    #[test]
    fn a_second_data_chunk_is_a_defect() {
        let format = chunk(b"fmt ", &format_chunk(FORMAT_PCM, SampleFormat::CD));
        let first = chunk(b"data", b"samples.");
        let second = chunk(b"data", b"more");
        let file = riff_file(&[format, first, chunk(b"LIST", b"odd"), second]);
        let expected = Some("has a second data chunk".to_string());
        assert_eq!(samples(&file), (b"samples.".as_slice(), expected));

        let streamed = wave_file_with_length(b"textdata\0\0\0\0", 0);
        assert_eq!(samples(&streamed), (b"textdata\0\0\0\0".as_slice(), None));
    }

    #[test]
    fn invalid_files_are_errors() {
        let format = chunk(b"fmt ", &format_chunk(FORMAT_PCM, SampleFormat::CD));
        let data = chunk(b"data", b"1234");
        let float = chunk(b"fmt ", &format_chunk(3, SampleFormat::CD));
        let mut long_chunk = chunk(b"LIST", b"text");
        long_chunk[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        for (chunks, expected) in [
            (vec![], "has no data chunk"),
            (vec![format.clone()], "has no data chunk"),
            (
                vec![format.clone(), long_chunk, data.clone()],
                "has no data chunk",
            ),
            (vec![data.clone(), format], "has no fmt chunk"),
            (
                vec![chunk(b"fmt ", &[1, 0]), data.clone()],
                "incomplete fmt chunk",
            ),
            (vec![float, data], "WAVE format 0x0003"),
        ] {
            let error = find_samples(&riff_file(&chunks)).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }
}
