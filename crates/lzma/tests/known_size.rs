//! Tests of streams that end after the last symbol.
//!
//! The LZMA SDK wrote the stored streams with level 6, `reduceSize` set to the input size, and
//! `writeEndMark` set to zero.
#![forbid(unsafe_code)]

mod common;
use std::path::Path;

use common::{fixtures, stress_data, synthetic};
use lzma::{
    DecodeProgress, DecodeStatus, EndMarker, ErrorKind, LzmaDecoder, LzmaEncoder, StreamEnd,
};

/// The names of the stored streams, with the kind and the length of the input.
const STREAM_NAMES: [&str; 16] = [
    "zero-0",
    "zero-1",
    "random-5",
    "mixed-2048",
    "blocks-4095",
    "stress15-4096",
    "mixed-4097",
    "zero-18816",
    "ramp-18816",
    "alternate-18816",
    "blocks-18816",
    "mixed-18816",
    "random-18816",
    "stress3-18816",
    "stress15-18816",
    "stress3-65536",
];
/// The dictionary size that holds the input of every stored stream.
const LARGEST_DICTIONARY: u32 = 65536;

/// A stored stream without an end marker and its expected output.
struct Stream {
    name: &'static str,
    dictionary: u32,
    original: Vec<u8>,
    compressed: Vec<u8>,
}

impl Stream {
    /// Return the end that a decoder expects for this stream.
    fn end(&self) -> StreamEnd {
        StreamEnd::OutputSize(self.original.len() as u64)
    }

    /// Return the result of a call that decodes this complete stream.
    fn finished(&self) -> DecodeProgress {
        DecodeProgress {
            input_consumed: self.compressed.len(),
            output_written: self.original.len(),
            status: DecodeStatus::Finished,
        }
    }
}

/// Load the stored streams and create their expected output.
fn streams() -> Vec<Stream> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures_without_marker");
    STREAM_NAMES
        .into_iter()
        .map(|name| {
            let (kind, length) = name.split_once('-').unwrap();
            let length: usize = length.parse().unwrap();
            let original = match kind.strip_prefix("stress") {
                Some(mask) => stress_data(73, length, mask.parse().unwrap()),
                None => synthetic(kind, length),
            };
            Stream {
                name,
                dictionary: (length as u32).max(4096),
                original,
                compressed: std::fs::read(directory.join(format!("{name}.lzma"))).unwrap(),
            }
        })
        .collect()
}

/// Return the stored streams with less than 2000 compressed bytes.
fn small_streams() -> Vec<Stream> {
    let mut streams = streams();
    streams.retain(|stream| stream.compressed.len() < 2000);
    streams
}

/// Advance a pseudo random state and return it.
fn next_random(state: &mut u32) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state as usize
}

/// Decode with random input and output pieces and return the consumed length and the output.
fn decode_pieces(
    decoder: &mut LzmaDecoder,
    compressed: &[u8],
    state: &mut u32,
    largest_input: usize,
    largest_output: usize,
) -> Result<(usize, Vec<u8>), ErrorKind> {
    let mut input_position = 0;
    let mut input_end = 0;
    let mut output = Vec::new();
    loop {
        let capacity = next_random(state) % (largest_output + 1);
        let mut buffer = vec![0; capacity];
        let progress = decoder
            .decode(
                &compressed[input_position..input_end],
                &mut buffer,
                input_end == compressed.len(),
            )
            .map_err(|error| error.kind)?;
        input_position += progress.input_consumed;
        output.extend_from_slice(&buffer[..progress.output_written]);
        match progress.status {
            DecodeStatus::Finished => return Ok((input_position, output)),
            DecodeStatus::NeedsInput => {
                assert_eq!(input_position, input_end);
                assert!(input_end < compressed.len());
                input_end += 1 + next_random(state) % largest_input;
                input_end = input_end.min(compressed.len());
            }
            DecodeStatus::NeedsOutput => assert_eq!(progress.output_written, capacity),
        }
    }
}

/// Require the exact bytes of the LZMA SDK from the encoder.
#[test]
fn exact_reference_output() {
    for stream in streams() {
        let mut encoder = LzmaEncoder::new(stream.dictionary, EndMarker::Omitted).unwrap();
        for _ in 0..2 {
            let mut output = vec![0; stream.compressed.len()];
            let length = encoder.encode(&stream.original, &mut output).unwrap();
            assert_eq!(length, output.len(), "{}", stream.name);
            assert_eq!(output, stream.compressed, "{}", stream.name);
        }
    }
}

/// Check every insufficient output capacity of the encoder.
#[test]
fn encoder_output_capacity() {
    let mut encoder = LzmaEncoder::new(4096, EndMarker::Omitted).unwrap();
    for stream in small_streams()
        .iter()
        .filter(|stream| stream.original.len() <= 4096)
    {
        for capacity in 0..stream.compressed.len() {
            let error = encoder
                .encode(&stream.original, &mut vec![0; capacity])
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::OutputTooSmall);
            assert_eq!(error.output_written, capacity);
        }
    }
}

/// Decode all stored streams with one decoder and check the exact consumed length.
#[test]
fn exact_consumed_length() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in streams() {
        let mut output = vec![0; stream.original.len()];
        decoder.reset(stream.end());
        let progress = decoder.decode(&stream.compressed, &mut output, true);
        assert_eq!(progress, Ok(stream.finished()), "{}", stream.name);
        assert_eq!(output, stream.original, "{}", stream.name);
    }
}

/// Leave trailing input and surplus output space untouched, also in later calls.
#[test]
fn trailing_input_and_surplus_output() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in streams() {
        for trailing in [[0; 32], [0xA5; 32]] {
            let mut compressed = stream.compressed.clone();
            compressed.extend_from_slice(&trailing);
            let mut output = vec![0xEE; stream.original.len() + 40];
            decoder.reset(stream.end());
            let progress = decoder.decode(&compressed, &mut output, true);
            assert_eq!(progress, Ok(stream.finished()), "{}", stream.name);
            let (decoded, surplus) = output.split_at(stream.original.len());
            assert_eq!(decoded, stream.original, "{}", stream.name);
            assert!(surplus.iter().all(|byte| *byte == 0xEE));
            let progress = decoder.decode(&trailing, &mut output, true).unwrap();
            assert_eq!(
                progress,
                DecodeProgress {
                    input_consumed: 0,
                    output_written: 0,
                    status: DecodeStatus::Finished,
                }
            );
        }
    }
}

/// Leave trailing input unconsumed when the stream ends inside of the small input buffer.
#[test]
fn trailing_input_in_pieces() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in small_streams() {
        let size = stream.compressed.len();
        for trailing in [[0; 32], [0xA5; 32]] {
            let mut compressed = stream.compressed.clone();
            compressed.extend_from_slice(&trailing);

            for piece in [1, 2, 3, 7, 19, 20, 21, 64] {
                let mut output = vec![0; stream.original.len()];
                let mut consumed = 0;
                let mut written = 0;
                let mut input_end = 0;
                decoder.reset(stream.end());
                loop {
                    let progress = decoder
                        .decode(
                            &compressed[consumed..input_end],
                            &mut output[written..],
                            input_end == compressed.len(),
                        )
                        .unwrap();
                    consumed += progress.input_consumed;
                    written += progress.output_written;
                    if progress.status == DecodeStatus::Finished {
                        break;
                    }
                    assert_eq!(progress.status, DecodeStatus::NeedsInput);
                    assert_eq!(consumed, input_end);
                    input_end = (input_end + piece).min(compressed.len());
                }
                assert_eq!(consumed, size, "{} {piece}", stream.name);
                assert_eq!(output, stream.original, "{} {piece}", stream.name);
            }

            for cut in size.saturating_sub(24)..size {
                let mut output = vec![0; stream.original.len()];
                decoder.reset(stream.end());
                let initial = decoder
                    .decode(&compressed[..cut], &mut output, false)
                    .unwrap();
                assert_eq!(initial.input_consumed, cut);
                let progress = decoder
                    .decode(
                        &compressed[cut..],
                        &mut output[initial.output_written..],
                        true,
                    )
                    .unwrap();
                assert_eq!(progress.status, DecodeStatus::Finished);
                assert_eq!(progress.input_consumed, size - cut, "{} {cut}", stream.name);
                assert_eq!(output, stream.original, "{} {cut}", stream.name);
            }
        }
    }
}

/// Decode the start of a stream with an output size above the 32-bit range.
#[test]
fn large_output_size() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in streams()
        .iter()
        .filter(|stream| stream.original.len() >= 2048)
    {
        let length = stream.original.len();
        for size in [1 << 32, (1 << 32) + length as u64, u64::MAX] {
            let mut output = vec![0; length];
            decoder.reset(StreamEnd::OutputSize(size));
            let (first, second) = output.split_at_mut(length / 2);
            let progress = decoder.decode(&stream.compressed, first, true).unwrap();
            assert_eq!(progress.status, DecodeStatus::NeedsOutput);
            assert_eq!(progress.output_written, first.len());
            let rest = &stream.compressed[progress.input_consumed..];
            let progress = decoder.decode(rest, second, true).unwrap();
            assert_eq!(progress.status, DecodeStatus::NeedsOutput);
            assert_eq!(progress.output_written, second.len());
            assert_eq!(progress.input_consumed, rest.len());
            assert_eq!(output, stream.original, "{} {size}", stream.name);
        }
    }
}

/// Reject a cut at every byte, and finish when the rest of the input follows.
#[test]
fn cut_at_every_byte() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in small_streams() {
        for cut in 0..stream.compressed.len() {
            let (first, second) = stream.compressed.split_at(cut);
            let mut output = vec![0; stream.original.len()];
            decoder.reset(stream.end());
            let error = decoder.decode(first, &mut output, true).unwrap_err();
            assert_eq!(error.kind, ErrorKind::TruncatedInput, "{}", stream.name);
            assert_eq!(error.input_consumed, cut);
            let error = decoder.decode(second, &mut output, true).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidState);

            decoder.reset(stream.end());
            let initial = decoder.decode(first, &mut output, false).unwrap();
            assert_eq!(initial.input_consumed, cut);
            assert_eq!(initial.status, DecodeStatus::NeedsInput);
            let progress = decoder
                .decode(second, &mut output[initial.output_written..], true)
                .unwrap();
            assert_eq!(progress.status, DecodeStatus::Finished);
            assert_eq!(progress.input_consumed, second.len());
            assert_eq!(output, stream.original, "{} {cut}", stream.name);
        }
    }
}

/// Reject an end marker at the end of the output and before it.
#[test]
fn end_marker_is_invalid() {
    for fixture in fixtures() {
        let mut decoder = LzmaDecoder::new(fixture.dictionary, StreamEnd::Marker).unwrap();
        for missing in [0, 1, 300] {
            let size = fixture.original.len() + missing;
            decoder.reset(StreamEnd::OutputSize(size as u64));
            let error = decoder
                .decode(&fixture.compressed, &mut vec![0; size], true)
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidData, "{}", fixture.name);
        }
    }
}

/// Reject a final range code that differs from zero.
#[test]
fn nonzero_final_code() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in streams() {
        let mut compressed = stream.compressed.clone();
        *compressed.last_mut().unwrap() ^= 1;
        decoder.reset(stream.end());
        let error = decoder
            .decode(&compressed, &mut vec![0; stream.original.len()], true)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidData, "{}", stream.name);
    }
}

/// Reject an output size that differs from the size of the encoded data.
#[test]
fn wrong_output_size() {
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in streams()
        .iter()
        .filter(|stream| stream.original.len() >= 2048)
    {
        let size = stream.original.len();
        for wrong_size in [0, 1, size / 2, size - 1] {
            decoder.reset(StreamEnd::OutputSize(wrong_size as u64));
            let result = decoder.decode(&stream.compressed, &mut vec![0; size], true);
            assert_eq!(
                result.unwrap_err().kind,
                ErrorKind::InvalidData,
                "{}",
                stream.name
            );
        }
        let mut output = vec![0; size + 1000];
        decoder.reset(StreamEnd::OutputSize(output.len() as u64));
        let result = decoder.decode(&stream.compressed, &mut output, true);
        assert_eq!(
            result.unwrap_err().kind,
            ErrorKind::TruncatedInput,
            "{}",
            stream.name
        );
    }
}

/// Encode and decode empty data.
#[test]
fn empty_data() {
    let mut compressed = [0xAA; 8];
    let mut encoder = LzmaEncoder::new(4096, EndMarker::Omitted).unwrap();
    assert_eq!(encoder.encode(&[], &mut compressed), Ok(5));
    assert_eq!(compressed, [0, 0, 0, 0, 0, 0xAA, 0xAA, 0xAA]);
    let mut decoder = LzmaDecoder::new(4096, StreamEnd::OutputSize(0)).unwrap();
    let progress = decoder.decode(&compressed, &mut [], true).unwrap();
    assert_eq!(progress.input_consumed, 5);
    assert_eq!(progress.output_written, 0);
    assert_eq!(progress.status, DecodeStatus::Finished);
    decoder.reset(StreamEnd::OutputSize(0));
    let error = decoder.decode(&[], &mut [], true).unwrap_err();
    assert_eq!(error.kind, ErrorKind::TruncatedInput);
    decoder.reset(StreamEnd::OutputSize(0));
    let error = decoder.decode(&[0, 0, 0, 0, 1], &mut [], true).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidData);
}

/// Decode with input and output in pieces, also through a dictionary smaller than the output.
#[test]
fn input_and_output_in_pieces() {
    let mut state = 97;
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    let mut small_encoder = LzmaEncoder::new(4096, EndMarker::Omitted).unwrap();
    let mut small_decoder = LzmaDecoder::new(4096, StreamEnd::Marker).unwrap();
    for stream in streams() {
        let mut compressed = vec![0; stream.original.len() * 2 + 1024];
        let length = small_encoder
            .encode(&stream.original, &mut compressed)
            .unwrap();
        compressed.truncate(length);
        for (largest_input, largest_output) in [(1, 1), (3, 40), (40, 3), (30, 700), (5000, 9000)] {
            decoder.reset(stream.end());
            let (consumed, output) = decode_pieces(
                &mut decoder,
                &stream.compressed,
                &mut state,
                largest_input,
                largest_output,
            )
            .unwrap();
            assert_eq!(consumed, stream.compressed.len(), "{}", stream.name);
            assert_eq!(output, stream.original, "{}", stream.name);

            small_decoder.reset(stream.end());
            let (consumed, output) = decode_pieces(
                &mut small_decoder,
                &compressed,
                &mut state,
                largest_input,
                largest_output,
            )
            .unwrap();
            assert_eq!(consumed, compressed.len(), "{}", stream.name);
            assert_eq!(output, stream.original, "{}", stream.name);
        }
    }
}

/// Decode damaged streams with one decoder, whole and in pieces, with the same result.
#[test]
fn damage_does_not_panic() {
    let mut state = 4711;
    let mut decoder = LzmaDecoder::new(LARGEST_DICTIONARY, StreamEnd::Marker).unwrap();
    for stream in small_streams() {
        let mut output = vec![0; stream.original.len()];
        for _ in 0..500 {
            let mut compressed = stream.compressed.clone();
            for _ in 0..1 + next_random(&mut state) % 3 {
                let position = next_random(&mut state) % compressed.len();
                compressed[position] = next_random(&mut state) as u8;
            }
            compressed.truncate(compressed.len() - next_random(&mut state) % 4);
            decoder.reset(stream.end());
            let whole = decoder
                .decode(&compressed, &mut output, true)
                .map(|progress| {
                    assert_eq!(progress.status, DecodeStatus::Finished);
                    assert_eq!(progress.output_written, output.len());
                    (progress.input_consumed, output.clone())
                })
                .map_err(|error| error.kind);
            decoder.reset(stream.end());
            let pieces = decode_pieces(&mut decoder, &compressed, &mut state, 60, 400);
            assert_eq!(pieces, whole, "{}", stream.name);
        }
        decoder.reset(stream.end());
        let progress = decoder.decode(&stream.compressed, &mut output, true);
        assert_eq!(progress, Ok(stream.finished()), "{}", stream.name);
        assert_eq!(output, stream.original, "{}", stream.name);
    }
}
